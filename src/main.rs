mod ledger;
mod screens;
mod tpm;
mod vault;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use rusqlite::TransactionBehavior;
use serde_json::Value;
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::{ffi::OsStrExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Parser)]
#[command(
    version,
    about = "本地记忆树、屏和退场底账",
    disable_help_subcommand = true
)]
struct Cli {
    #[arg(long, value_name = "DIRECTORY")]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Clone, Copy, ValueEnum)]
enum SearchMode {
    All,
    Tree,
    Db,
}

#[derive(Subcommand)]
enum Action {
    Tree {
        path: Option<String>,
        #[arg(short = 'L', long)]
        depth: Option<usize>,
    },
    Read {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    Touch {
        path: String,
    },
    Jump {
        link: String,
        target: String,
    },
    Mv {
        source: String,
        destination: String,
    },
    Rm {
        path: String,
        #[arg(long)]
        reason: String,
    },
    Screen {
        #[arg(allow_hyphen_values = true)]
        args: Vec<String>,
    },
    Find {
        query: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long, default_value = "all")]
        mode: SearchMode,
    },
    Sql {
        query: String,
    },
    Get {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    Commit {
        message: String,
    },
    Seal,
    Unseal,
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

fn effective_home(home: Option<PathBuf>) -> Result<PathBuf> {
    let home = home
        .or_else(|| {
            std::env::var_os("COLO_HOME")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".colo")))
        .context("请设置 COLO_HOME 或提供 --home")?;
    Ok(std::path::absolute(home)?)
}

fn extension_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_alphanumeric())
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn extension(home: &Path, name: &OsStr) -> Option<PathBuf> {
    let name = name.to_str().filter(|name| extension_name(name))?;
    let directory = home.join("cli");
    if !fs::symlink_metadata(&directory).ok()?.is_dir() {
        return None;
    }
    let path = directory.join(format!("colo-{name}"));
    if !fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: c_path is a live, NUL-terminated pathname.
    if unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            libc::X_OK,
            libc::AT_EACCESS,
        )
    } != 0
    {
        return None;
    }
    if let Ok(file) = fs::File::open(&path) {
        let mut header = Vec::new();
        file.take(4).read_to_end(&mut header).ok()?;
        if !header.starts_with(b"#!") && header != b"\x7fELF" {
            return None;
        }
    }
    Some(path)
}

struct ExecVector {
    _strings: Vec<CString>,
    pointers: Vec<*const libc::c_char>,
}

// SAFETY: the pointers refer to immutable, owned CString allocations.
unsafe impl Send for ExecVector {}
// SAFETY: neither the strings nor their pointers change after construction.
unsafe impl Sync for ExecVector {}

impl ExecVector {
    fn new(strings: Vec<CString>) -> Self {
        let pointers = strings
            .iter()
            .map(|item| item.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        Self {
            _strings: strings,
            pointers,
        }
    }

    fn as_ptr(&self) -> *const *const libc::c_char {
        self.pointers.as_ptr()
    }
}

fn exec_extension(path: &Path, args: &[OsString], home: &Path) -> Result<()> {
    let executable = CString::new(path.as_os_str().as_bytes())?;
    let argv = ExecVector::new(
        std::iter::once(Ok(executable.clone()))
            .chain(args.iter().map(|arg| CString::new(arg.as_bytes())))
            .collect::<std::result::Result<Vec<_>, _>>()?,
    );
    let env = ExecVector::new(
        std::env::vars_os()
            .filter(|(key, _)| key != "COLO_HOME")
            .chain([(OsString::from("COLO_HOME"), home.as_os_str().to_owned())])
            .map(|(key, value)| CString::new([key.as_bytes(), b"=", value.as_bytes()].concat()))
            .collect::<std::result::Result<Vec<_>, _>>()?,
    );
    let mut process = Command::new(path);
    // CommandExt::exec uses execvp on Linux. Call execve in the hook so that
    // ENOEXEC is returned as an error instead of starting a fallback shell.
    // SAFETY: the hook calls only execve and reads errno if it returns.
    unsafe {
        process.pre_exec(move || {
            libc::execve(executable.as_ptr(), argv.as_ptr(), env.as_ptr());
            Err(io::Error::last_os_error())
        });
    }
    Err(process.exec().into())
}

fn print_help(home: Option<&Path>) -> Result<()> {
    let mut app = Cli::command();
    let builtins: Vec<_> = app
        .get_subcommands()
        .map(|cmd| cmd.get_name().to_owned())
        .collect();
    let mut names: Vec<_> = home
        .into_iter()
        .flat_map(|home| {
            fs::read_dir(home.join("cli"))
                .into_iter()
                .flatten()
                .flatten()
        })
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|name| name.strip_prefix("colo-").map(str::to_owned))
        .filter(|name| {
            !builtins.contains(name)
                && home.is_some_and(|home| extension(home, OsStr::new(name)).is_some())
        })
        .collect();
    names.sort();
    if !names.is_empty() {
        app = app.after_help(format!("本地扩展:\n  {}", names.join("\n  ")));
    }
    app.print_help()?;
    Ok(())
}

fn top_help_home(args: &[OsString]) -> Option<Option<PathBuf>> {
    match args {
        [flag] if flag == "--help" || flag == "-h" => Some(None),
        [home, path, flag] if home == "--home" && (flag == "--help" || flag == "-h") => {
            Some(Some(path.into()))
        }
        [home, flag] if flag == "--help" || flag == "-h" => home
            .to_str()?
            .strip_prefix("--home=")
            .map(|path| Some(PathBuf::from(path))),
        _ => None,
    }
}

fn lines(values: impl IntoIterator<Item = String>) -> Vec<u8> {
    let mut output = Vec::new();
    for value in values {
        output.extend_from_slice(value.as_bytes());
        output.push(b'\n');
    }
    output
}

fn json_lines(values: impl IntoIterator<Item = Value>) -> Vec<u8> {
    lines(values.into_iter().map(|value| value.to_string()))
}

fn run(home: &Path, action: Action) -> Result<Vec<u8>> {
    let vault = vault::Vault::open(home)?;
    let mut db = ledger::open(home)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut undo = vault::Undo::default();
    let result = dispatch(&vault, &tx, action, &mut undo).and_then(|output| {
        tx.execute_batch("COMMIT")?;
        Ok(output)
    });
    if let Err(error) = result {
        undo.rollback().with_context(|| format!("{error:#}"))?;
        return Err(error);
    }
    result
}

fn dispatch(
    vault: &vault::Vault,
    db: &rusqlite::Connection,
    action: Action,
    undo: &mut vault::Undo,
) -> Result<Vec<u8>> {
    let (verb, paths, queries, ids, output) = match action {
        Action::Tree { path, depth } => {
            let path = vault::path(path.as_deref().unwrap_or("/"))?;
            let output = vault.tree(&path, depth)?;
            ("tree", vec![path], vec![], vec![], lines(output))
        }
        Action::Read { paths } => {
            let paths = paths
                .iter()
                .map(|item| vault::path(item))
                .collect::<Result<Vec<_>>>()?;
            let output = vault.read(&paths)?;
            ("read", paths, vec![], vec![], output)
        }
        Action::Touch { path } => {
            let path = vault::path(&path)?;
            vault.create(&path, b"")?;
            ("touch", vec![path.clone()], vec![], vec![], lines([path]))
        }
        Action::Jump { link, target } => {
            let path = vault.jump(&link, &target)?;
            ("jump", vec![path.clone()], vec![], vec![], lines([path]))
        }
        Action::Mv {
            source,
            destination,
        } => {
            let from = vault::path(&source)?;
            let to = vault::path(&destination)?;
            vault.move_node(&from, &to, undo)?;
            screens::remap(db, &from, &to)?;
            ("mv", vec![from, to.clone()], vec![], vec![], lines([to]))
        }
        Action::Rm { path, reason } => {
            let path = vault::path(&path)?;
            let entries = vault.retire(&path, undo)?;
            let id = ledger::retirement(db, &path, &reason, entries)?;
            ("rm", vec![path], vec![], vec![id.clone()], lines([id]))
        }
        Action::Screen { args } => {
            let (verb, output, paths) = screens::command(vault, db, &args)?;
            (verb, paths, vec![], vec![], lines(output))
        }
        Action::Find { query, scope, mode } => {
            if query.is_empty() {
                bail!("搜索词不能为空");
            }
            let scope = scope.map(|scope| vault::path(&scope)).transpose()?;
            let mut paths: Vec<_> = scope.iter().cloned().collect();
            let mut ids = Vec::new();
            let mut results = Vec::new();
            if !matches!(mode, SearchMode::Db) {
                for value in vault.find(&query, scope.as_deref().unwrap_or("/"))? {
                    if let Some(path) = value["path"].as_str() {
                        paths.push(path.to_owned());
                    }
                    results.push(value);
                }
            }
            if !matches!(mode, SearchMode::Tree) {
                for value in ledger::find(db, &query, scope.as_deref())? {
                    if let Some(id) = value["id"].as_str() {
                        ids.push(id.to_owned());
                    }
                    if let Some(path) = value["scope"].as_str() {
                        paths.push(path.to_owned());
                    }
                    results.push(value);
                }
            }
            ("find", paths, vec![query], ids, json_lines(results))
        }
        Action::Sql { query } => (
            "sql",
            vec![],
            vec![],
            vec![],
            json_lines([ledger::sql(vault.home(), &query)?]),
        ),
        Action::Get { ids } => {
            let results = ids
                .iter()
                .map(|id| ledger::get(db, id))
                .collect::<Result<Vec<_>>>()?;
            let paths = results
                .iter()
                .filter_map(|item| item["scope"].as_str())
                .map(str::to_owned)
                .collect();
            ("get", paths, vec![], ids, json_lines(results))
        }
        Action::Commit { message } => (
            "commit",
            vec![],
            vec![],
            vec![],
            lines([vault.commit(&message)?]),
        ),
        Action::Seal | Action::Unseal | Action::External(_) => unreachable!(),
    };
    ledger::activity(db, verb, &paths, &queries, &ids)?;
    Ok(output)
}

fn entry() -> Result<()> {
    let args: Vec<_> = std::env::args_os().collect();
    if let Some(home) = top_help_home(&args[1..]) {
        return print_help(effective_home(home).ok().as_deref());
    }
    let cli = Cli::try_parse_from(args).unwrap_or_else(|error| error.exit());
    match cli.command {
        Some(Action::Seal) => tpm::stream(true),
        Some(Action::Unseal) => tpm::stream(false),
        Some(Action::External(parts)) => {
            let home = effective_home(cli.home)?;
            let (name, args) = parts.split_first().context("缺少命令")?;
            let path = extension(&home, name).with_context(|| format!("未知命令 {:?}", name))?;
            exec_extension(&path, args, &home)
        }
        Some(action) => io::stdout()
            .lock()
            .write_all(&run(&effective_home(cli.home)?, action)?)
            .map_err(Into::into),
        None => print_help(effective_home(cli.home).ok().as_deref()),
    }
}

fn main() {
    if let Err(error) = entry() {
        eprintln!("colo: {error:#}");
        std::process::exit(1);
    }
}
