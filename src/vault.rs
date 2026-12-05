use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::ffi::CString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::{
    ffi::OsStrExt,
    fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const PREFIX: &str = "@jump__";

pub struct Vault {
    home: PathBuf,
    root: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Directory,
    File,
    Jump,
    Missing,
    Protected,
}

fn parent(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((head, _)) if !head.is_empty() => head,
        _ => "/",
    }
}

fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn parts(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|part| !part.is_empty())
}

fn join(root: &str, part: &str) -> String {
    format!("{}/{part}", root.trim_end_matches('/'))
}

fn address(current: &str, requested: &str) -> Result<String> {
    let mut result: Vec<&str> = if requested.starts_with('/') {
        Vec::new()
    } else {
        parts(current).collect()
    };
    for part in parts(requested) {
        match part {
            "." => (),
            ".." => {
                if result.pop().is_none() {
                    bail!("路径超出 vault");
                }
            }
            name if name.eq_ignore_ascii_case(".git") || name.contains('\0') => {
                bail!("路径含受保护或无效组件")
            }
            name => result.push(name),
        }
    }
    Ok(format!("/{}", result.join("/")))
}

pub fn path(value: &str) -> Result<String> {
    address("/", value)
}

pub fn inside(value: &str, root: &str) -> bool {
    root == "/"
        || value == root
        || value
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub fn remap(value: &str, from: &str, to: &str) -> String {
    if inside(value, from) {
        format!("{to}{}", &value[from.len()..])
    } else {
        value.to_owned()
    }
}

pub fn ancestors(mut path: &str) -> Vec<String> {
    let mut result = Vec::new();
    while path != "/" {
        path = parent(path);
        result.push(path.to_owned());
    }
    result.reverse();
    result
}

fn relative(target: &str, from: &str) -> String {
    let target: Vec<_> = parts(target).collect();
    let source: Vec<_> = parts(from).collect();
    let same = target
        .iter()
        .zip(&source)
        .take_while(|(a, b)| a == b)
        .count();
    let result = std::iter::repeat_n("..", source.len() - same)
        .chain(target[same..].iter().copied())
        .collect::<Vec<_>>()
        .join("/");
    if result.is_empty() {
        ".".into()
    } else {
        result
    }
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

impl Vault {
    pub fn open(home: &Path) -> Result<Self> {
        let root = home.join("vault");
        if let Some(root_metadata) = metadata(&root)? {
            if !root_metadata.is_dir() {
                bail!("vault 须为普通目录");
            }
        } else {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&root)?;
        }
        Ok(Self {
            home: home.to_owned(),
            root,
        })
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    fn physical(&self, path: &str) -> Result<PathBuf> {
        let mut physical = self.root.clone();
        for component in parts(path) {
            physical.push(component);
            if let Some(info) = metadata(&physical)? {
                if !info.is_dir() && !info.is_file() {
                    bail!("路径含符号链接或特殊节点");
                }
            }
        }
        Ok(physical)
    }

    pub fn kind(&self, path: &str) -> Kind {
        match self.physical(path).and_then(|file| metadata(&file)) {
            Ok(Some(info)) if info.is_dir() => Kind::Directory,
            Ok(Some(_)) if name(path).starts_with(PREFIX) => Kind::Jump,
            Ok(Some(_)) => Kind::File,
            Ok(None) => Kind::Missing,
            Err(_) => Kind::Protected,
        }
    }

    pub fn children(&self, path: &str) -> Result<Vec<String>> {
        if self.kind(path) != Kind::Directory {
            return Ok(Vec::new());
        }
        let mut result = Vec::new();
        for entry in fs::read_dir(self.physical(path)?)? {
            let name = entry?
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("节点名须为 UTF-8"))?;
            if !name.eq_ignore_ascii_case(".git") {
                result.push(join(path, &name));
            }
        }
        result.sort();
        Ok(result)
    }

    fn walk(&self, root: &str, max: Option<usize>) -> Result<Vec<(String, usize, Kind)>> {
        let mut pending = vec![(root.to_owned(), 0)];
        let mut nodes = Vec::new();
        while let Some((path, level)) = pending.pop() {
            let kind = self.kind(&path);
            if kind == Kind::Directory && max.is_none_or(|depth| level < depth) {
                pending.extend(
                    self.children(&path)?
                        .into_iter()
                        .rev()
                        .map(|path| (path, level + 1)),
                );
            }
            nodes.push((path, level, kind));
        }
        Ok(nodes)
    }

    pub fn jump_target(&self, link: &str) -> Result<String> {
        let body = fs::read_to_string(self.physical(link)?)?;
        let target = body.strip_suffix('\n').unwrap_or(&body);
        if target.is_empty() {
            bail!("跳转缺少目标");
        }
        address(parent(link), target)
    }

    pub fn describe(&self, path: &str) -> String {
        match self.kind(path) {
            Kind::Directory if path != "/" => format!("{path}/"),
            Kind::Missing => format!("{path} [缺失]"),
            Kind::Protected => format!("{path} [受保护]"),
            Kind::Jump => match self.jump_target(path) {
                Ok(target) => {
                    let missing = matches!(self.kind(&target), Kind::Missing | Kind::Protected);
                    format!("{path} -> {target}{}", if missing { " [失效]" } else { "" })
                }
                Err(_) => format!("{path} [失效跳转]"),
            },
            _ => path.to_owned(),
        }
    }

    pub fn tree(&self, root: &str, depth: Option<usize>) -> Result<Vec<String>> {
        if self.kind(root) == Kind::Missing {
            bail!("树路径不存在");
        }
        Ok(self
            .walk(root, depth)?
            .iter()
            .map(|(path, level, _)| format!("{}{}", "  ".repeat(*level), self.describe(path)))
            .collect())
    }

    pub fn read(&self, paths: &[String]) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        for path in paths {
            if !matches!(self.kind(path), Kind::File | Kind::Jump) {
                bail!("读取目标须为普通文件");
            }
            writeln!(output, "== {} ==", self.describe(path))?;
            let bytes = fs::read(self.physical(path)?)?;
            for (index, line) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
                write!(output, "{:5}  ", index + 1)?;
                output.extend_from_slice(line);
                if !line.ends_with(b"\n") {
                    output.push(b'\n');
                }
            }
        }
        Ok(output)
    }

    pub fn create(&self, path: &str, content: &[u8]) -> Result<()> {
        if path == "/" {
            bail!("根节点受保护");
        }
        let file = self.physical(path)?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(file.parent().unwrap())?;
        create_file(&file, content, 0o600).with_context(|| format!("无法创建 {path}"))
    }

    pub fn jump(&self, link: &str, target: &str) -> Result<String> {
        let link = path(link)?;
        if link == "/" || target.is_empty() {
            bail!("跳转需要名称和目标");
        }
        let link = if name(&link).starts_with(PREFIX) {
            link
        } else {
            join(parent(&link), &format!("{PREFIX}{}", name(&link)))
        };
        address(parent(&link), target)?;
        self.create(&link, format!("{target}\n").as_bytes())?;
        Ok(link)
    }

    pub fn find(&self, query: &str, scope: &str) -> Result<Vec<Value>> {
        let needle = query.to_lowercase();
        let mut results = Vec::new();
        for (path, _, kind) in self.walk(scope, None)? {
            if matches!(kind, Kind::Missing | Kind::Protected) {
                continue;
            }
            let label = self.describe(&path);
            if label.to_lowercase().contains(&needle) {
                results.push(json!({"source": "tree", "path": path, "match": label}));
            }
            if kind == Kind::File {
                let bytes = fs::read(self.physical(&path)?)?;
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    for (index, line) in text.lines().enumerate() {
                        if line.to_lowercase().contains(&needle) {
                            results.push(json!({"source": "tree", "path": path, "line": index + 1, "match": line}));
                        }
                    }
                }
            }
        }
        Ok(results)
    }

    pub fn move_node(&self, from: &str, to: &str, undo: &mut Undo) -> Result<()> {
        if from == "/"
            || to == "/"
            || inside(to, from)
            || matches!(self.kind(from), Kind::Missing | Kind::Protected)
            || self.kind(to) != Kind::Missing
            || self.kind(parent(to)) != Kind::Directory
        {
            bail!("源或目标无效，或者目标已存在");
        }
        let mut edits = Vec::new();
        for (link, _, kind) in self.walk("/", None)? {
            if kind != Kind::Jump {
                continue;
            }
            let Ok(target) = self.jump_target(&link) else {
                continue;
            };
            let old = fs::read(self.physical(&link)?)?;
            let mode = fs::metadata(self.physical(&link)?)?.permissions().mode();
            let moved = remap(&link, from, to);
            let destination = remap(&target, from, to);
            let body = std::str::from_utf8(&old)?;
            let text = body.strip_suffix('\n').unwrap_or(body);
            if address(parent(&moved), text).as_deref().ok() == Some(destination.as_str()) {
                continue;
            }
            let target = if text.starts_with('/') {
                destination
            } else {
                relative(&destination, parent(&moved))
            };
            edits.push((self.physical(&moved)?, old, format!("{target}\n"), mode));
        }
        let source = self.physical(from)?;
        let destination = self.physical(to)?;
        rename(&source, &destination)?;
        undo.actions.push(Repair::Rename(destination, source));
        for (path, previous, contents, mode) in edits {
            replace_file(&path, contents.as_bytes(), mode)?;
            undo.actions.push(Repair::Rewrite(path, previous, mode));
        }
        Ok(())
    }

    pub fn retire(&self, path: &str, undo: &mut Undo) -> Result<Vec<Value>> {
        if path == "/" {
            bail!("根节点受保护");
        }
        let mut files = Vec::new();
        let mut entries = Vec::new();
        for (path, _, kind) in self.walk(path, None)? {
            let label = match kind {
                Kind::Directory => "dir",
                Kind::File => "file",
                Kind::Jump => "jump",
                _ => bail!("节点不存在或子树含受保护节点"),
            };
            let physical = self.physical(&path)?;
            let mode = fs::metadata(&physical)?.permissions().mode();
            let data = (kind != Kind::Directory)
                .then(|| fs::read(&physical))
                .transpose()?;
            let mut entry = json!({"path": path, "kind": label});
            if let Some(data) = &data {
                match std::str::from_utf8(data) {
                    Ok(text) => entry["text"] = json!(text),
                    Err(_) => entry["base64"] = json!(STANDARD.encode(data)),
                }
            }
            entries.push(entry);
            files.push((physical, data, mode));
        }
        for (path, data, mode) in files.into_iter().rev() {
            if data.is_none() {
                fs::remove_dir(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
            undo.actions.push(Repair::Restore(path, data, mode));
        }
        Ok(entries)
    }

    pub fn commit(&self, message: &str) -> Result<String> {
        let dot_git = self.home.join(".git");
        match metadata(&dot_git)? {
            Some(info) if info.is_dir() => (),
            Some(_) => bail!("实例 Git 路径须为普通目录"),
            None => {
                self.git(
                    &["init", "--quiet", "--template=", "--initial-branch=main"],
                    None,
                )?;
            }
        }
        let mut files = Vec::new();
        for dir in ["vault", "cli"] {
            let path = self.home.join(dir);
            if let Some(info) = metadata(&path)? {
                if !info.is_dir() {
                    bail!("{dir} 须为普通目录");
                }
                collect_files(&path, &mut files)?;
            }
        }
        let mut index = Vec::new();
        for path in files {
            let path = path.strip_prefix(&self.home)?;
            let mode = if fs::metadata(self.home.join(path))?.permissions().mode() & 0o100 == 0 {
                "100644"
            } else {
                "100755"
            };
            let hash = self.git_os(
                &[
                    OsStr::new("hash-object"),
                    OsStr::new("--no-filters"),
                    OsStr::new("-w"),
                    OsStr::new("--"),
                    path.as_os_str(),
                ],
                None,
            )?;
            write!(index, "{mode} {}\t", git_text(&hash)?)?;
            index.extend_from_slice(path.as_os_str().as_bytes());
            index.push(0);
        }
        let parent = self.git_run(&["rev-parse", "--verify", "--quiet", "HEAD"], None)?;
        let parent = match parent.status.code() {
            Some(0) => Some(git_text(&parent.stdout)?),
            Some(1) => None,
            _ => bail!("无法读取 Git HEAD"),
        };
        self.git(&["read-tree", "--empty"], None)?;
        self.git(&["update-index", "-z", "--index-info"], Some(&index))?;
        let tree = git_text(&self.git(&["write-tree"], None)?)?;
        if let Some(parent) = &parent {
            if git_text(&self.git(&["rev-parse", &format!("{parent}^{{tree}}")], None)?)? == tree {
                return Ok("没有待提交的文件变更".into());
            }
        }
        let mut args = vec!["commit-tree", &tree];
        if let Some(parent) = &parent {
            args.extend(["-p", parent]);
        }
        args.extend(["-F", "-"]);
        let commit = git_text(&self.git(&args, Some(message.as_bytes()))?)?;
        let zero = "0".repeat(commit.len());
        self.git(
            &[
                "update-ref",
                "HEAD",
                &commit,
                parent.as_deref().unwrap_or(&zero),
            ],
            None,
        )?;
        Ok(commit)
    }

    fn git(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> {
        self.git_os(&args.iter().map(OsStr::new).collect::<Vec<_>>(), input)
    }

    fn git_os(&self, args: &[&OsStr], input: Option<&[u8]>) -> Result<Vec<u8>> {
        let output = self.git_run(args, input)?;
        if !output.status.success() {
            bail!(
                "Git 操作失败：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(output.stdout)
    }

    fn git_run(&self, args: &[impl AsRef<OsStr>], input: Option<&[u8]>) -> Result<Output> {
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.as_bytes().starts_with(b"GIT_") {
                command.env_remove(key);
            }
        }
        let mut child = command
            .current_dir(&self.home)
            .envs([
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_AUTHOR_NAME", "Colo"),
                ("GIT_AUTHOR_EMAIL", "colo@localhost"),
                ("GIT_COMMITTER_NAME", "Colo"),
                ("GIT_COMMITTER_EMAIL", "colo@localhost"),
            ])
            .args(args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("无法启动 git")?;
        if let Some(input) = input {
            child.stdin.take().unwrap().write_all(input)?;
        }
        Ok(child.wait_with_output()?)
    }
}

use std::ffi::OsStr;

fn git_text(output: &[u8]) -> Result<String> {
    Ok(std::str::from_utf8(output)?.trim().to_owned())
}

fn collect_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name().as_bytes().eq_ignore_ascii_case(b".git") {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_files(&entry.path(), files)?;
        } else if kind.is_file() {
            files.push(entry.path());
        } else {
            bail!("Git 快照路径含符号链接或特殊节点");
        }
    }
    Ok(())
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both paths are live C strings and the operation does not overwrite its target.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn create_file(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    file.write_all(contents)?;
    Ok(())
}

fn replace_file(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    temp.write_all(contents)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temp.persist(path)?;
    Ok(())
}

#[derive(Default)]
pub struct Undo {
    actions: Vec<Repair>,
}

enum Repair {
    Rename(PathBuf, PathBuf),
    Rewrite(PathBuf, Vec<u8>, u32),
    Restore(PathBuf, Option<Vec<u8>>, u32),
}

impl Undo {
    pub fn rollback(&mut self) -> Result<()> {
        let mut errors = Vec::new();
        let mut directories = Vec::new();
        for action in self.actions.drain(..).rev() {
            let result = match action {
                Repair::Rename(from, to) => rename(&from, &to),
                Repair::Rewrite(path, bytes, mode) => replace_file(&path, &bytes, mode),
                Repair::Restore(path, Some(bytes), mode) => create_file(&path, &bytes, mode)
                    .and_then(|()| {
                        Ok(fs::set_permissions(path, fs::Permissions::from_mode(mode))?)
                    }),
                Repair::Restore(path, None, mode) => {
                    let result = DirBuilder::new().mode(0o700).create(&path);
                    if result.is_ok() {
                        directories.push((path, mode));
                    }
                    result.map_err(Into::into)
                }
            };
            if let Err(error) = result {
                errors.push(error.to_string());
            }
        }
        for (path, mode) in directories.into_iter().rev() {
            if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(mode)) {
                errors.push(error.to_string());
            }
        }
        if !errors.is_empty() {
            bail!("文件操作回滚失败：{}", errors.join(", "));
        }
        Ok(())
    }
}
