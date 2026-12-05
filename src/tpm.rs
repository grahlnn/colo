use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::fd::FromRawFd;
use std::path::Path;
use std::process::{Command, Stdio};

// systemd src/shared/creds-util.h: TPM2 HMAC IDs with and without a public-key
// policy, and their pinned-SRK successors. systemd authenticates the envelope.
const TPM_IDS: [[u8; 16]; 4] = [
    0x0c7cc07b117645919c4b0bea08bc20fe_u128.to_be_bytes(),
    0xfaf7eb9341e3412ca1a436f95a29362f_u128.to_be_bytes(),
    0xd4062dfb71ad4c86804b40ef1180f1fc_u128.to_be_bytes(),
    0x5e2d5c7603724eaf843c6fb5f64098f5_u128.to_be_bytes(),
];

fn is_tpm(file: &mut File) -> Result<bool> {
    file.seek(SeekFrom::Start(0))?;
    let mut prefix = Vec::new();
    for byte in BufReader::new(file).bytes() {
        let byte = byte?;
        if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
            continue;
        }
        prefix.push(byte);
        if prefix.len() == 24 {
            break;
        }
    }
    Ok(STANDARD
        .decode(prefix)
        .ok()
        .is_some_and(|bytes| TPM_IDS.iter().any(|id| bytes.starts_with(id))))
}

fn tpm_present() -> bool {
    fs::read_dir("/sys/class/tpm")
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().starts_with("tpm"))
}

fn envelope() -> Result<File> {
    // SAFETY: the name is a static C string. A successful call returns a new owned fd.
    let fd = unsafe { libc::memfd_create(c"colo-tpm-envelope".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: fd is valid and ownership has not been transferred.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn command(tool: &Path, seal: bool) -> Command {
    let mut command = Command::new(tool);
    command
        .env_clear()
        .env("SYSTEMD_LOG_TARGET", "null")
        .args(["--no-pager", "--name=colo-seal", "--newline=no"])
        .stderr(Stdio::null());
    if seal {
        command.args(["--with-key=tpm2", "--tpm2-pcrs=", "encrypt", "-", "-"]);
    } else {
        command.args(["decrypt", "-", "-"]);
    }
    command
}

fn require_success(command: &mut Command) -> Result<()> {
    if !command
        .status()
        .context("无法启动 /usr/bin/systemd-creds")?
        .success()
    {
        if !tpm_present() {
            bail!("没有可用的本机 TPM 2.0 设备");
        }
        bail!("TPM 2.0 操作失败，请检查设备权限或封装完整性");
    }
    Ok(())
}

pub fn stream(seal: bool) -> Result<()> {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    if seal && unsafe { libc::geteuid() } != 0 {
        if !tpm_present() {
            bail!("没有可用的本机 TPM 2.0 设备");
        }
        // systemd 257's unprivileged encryption IPC can select a key in auto mode.
        bail!("seal 须以 root 运行，以直接使用本机 TPM 2.0");
    }
    let tool = Path::new("/usr/bin/systemd-creds");
    let mut ciphertext = envelope()?;
    let mut command = command(tool, seal);
    if seal {
        command
            .stdin(Stdio::inherit())
            .stdout(ciphertext.try_clone()?);
        require_success(&mut command)?;
    } else {
        io::copy(&mut io::stdin().lock(), &mut ciphertext)?;
    }
    if !is_tpm(&mut ciphertext)? {
        bail!("仅支持 systemd 的 TPM 2.0 专用封装");
    }
    ciphertext.seek(SeekFrom::Start(0))?;
    if seal {
        io::copy(&mut ciphertext, &mut io::stdout().lock())?;
    } else {
        command.stdin(ciphertext).stdout(Stdio::inherit());
        require_success(&mut command)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn checks_only_supported_envelope_types() -> Result<()> {
        for (id, allowed) in TPM_IDS
            .into_iter()
            .map(|id| (id, true))
            .chain([(0x058469daf6f54324800549da0f8ea2fb_u128.to_be_bytes(), false)])
        {
            let mut file = envelope()?;
            let encoded = STANDARD.encode([&id[..], b"synthetic fixture"].concat());
            writeln!(&mut file, "{}\n{}", &encoded[..9], &encoded[9..])?;
            assert_eq!(is_tpm(&mut file)?, allowed);
        }
        Ok(())
    }

    #[test]
    fn system_tool_receives_fixed_options_and_binary_streams() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let tool = directory.path().join("systemd-creds");
        fs::write(
            &tool,
            "#!/bin/sh\ncase \"$*\" in\n'--no-pager --name=colo-seal --newline=no --with-key=tpm2 --tpm2-pcrs= encrypt - -'|'--no-pager --name=colo-seal --newline=no decrypt - -') ;;\n*) exit 3 ;;\nesac\n[ \"$SYSTEMD_LOG_TARGET\" = null ] || exit 4\nexec /bin/cat\n",
        )?;
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700))?;
        let bytes: Vec<u8> = (0..=255).cycle().take(200_000).collect();
        for seal in [true, false] {
            let mut input = envelope()?;
            input.write_all(&bytes)?;
            input.seek(SeekFrom::Start(0))?;
            let mut output = envelope()?;
            let mut child = command(&tool, seal);
            child.stdin(input).stdout(output.try_clone()?);
            require_success(&mut child)?;
            output.seek(SeekFrom::Start(0))?;
            let mut received = Vec::new();
            output.read_to_end(&mut received)?;
            assert_eq!(received, bytes);
        }
        Ok(())
    }
}
