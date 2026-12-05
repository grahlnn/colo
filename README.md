# Colo

Colo 是 Linux 的本地记忆 CLI。用普通文件维护节点，用屏组织阅读入口，用 SQLite 查找退场记录。

## 安装

Linux x86-64 版静态链接，内置 SQLite 和 FTS5。使用 Git 快照时，系统需有 Git。在项目根目录运行：

```sh
install -Dm755 dist/colo-linux-x86_64 ~/.local/bin/colo
export PATH="$HOME/.local/bin:$PATH"
colo --version
colo --help
```

## 社区换书活动

数据目录可由 `--home` 或 `COLO_HOME` 指定，默认是 `~/.colo`。以下示例沿用同一个临时目录。节点路径从 `vault/` 起算。

```sh
export COLO_HOME="$(mktemp -d)"
colo touch '/换书活动/布置 清单/待确认'
colo touch '/公用资料 100%/打印须知'
colo touch '/归档/待整理'
printf '入口放指示牌\n签到桌上留两支笔\n' > "$COLO_HOME/vault/换书活动/布置 清单/说明.md"
colo tree '/换书活动' -L 2
colo read '/换书活动/布置 清单/说明.md' '/换书活动/布置 清单/待确认'
colo commit '保存换书活动布置清单'
```

`touch` 创建缺失的父目录和一个空文件。正文可以用编辑器修改，也可以由 agent 直接写入。用 `commit` 保存当前文件的 Git 版本。

```sh
colo jump '/换书活动/公用资料' '../公用资料 100%'
colo jump '/公用资料 100%/布置清单' '/换书活动/布置 清单'
colo screen set 当天 'open:/换书活动/布置 清单'
colo screen set 准备 'min:/换书活动/布置 清单' 'min:/公用资料 100%'
colo screen 当天
colo screen set 准备 '-/公用资料 100%'
colo mv '/换书活动/布置 清单' '/归档/布置 清单'
colo screen 当天
colo screen rm 准备
```

跳转保存为 `@jump__公用资料` 这样的文本文件，正文是原样目标路径。相对地址从跳转的父目录起算，以 `/` 开头的地址从 `vault/` 起算。`open` 显示直接子项，`min` 显示挂载节点。屏也会跟随继承的跳转。移动会更新受影响的跳转和屏挂载。

```sh
colo find '指示牌' --mode tree
retirement=$(colo rm '/归档/布置 清单' --reason '换书活动已结束')
colo get "$retirement"
colo find '指示牌' --mode db --scope '/归档'
colo sql "SELECT id, role FROM events WHERE role='retirement' ORDER BY id DESC"
```

退场记录保存原因、目录结构和文件内容。文本在 `text` 字段中，二进制文件在 `base64` 字段中。`find` 默认查找节点和底账，`--scope` 按路径筛选。`sql` 接受只读查询。Git 快照包含实例内的 `vault/` 和 `cli/`。

## 本地扩展

在实例的 `cli/` 目录中放入可执行文件 `colo-命令名`。例如，下面的 `colo-stats` 用 SQL 按命令统计社区换书活动的交互次数。

```sh
mkdir -p "$COLO_HOME/cli"
cat > "$COLO_HOME/cli/colo-stats" <<'SCRIPT'
#!/bin/sh
exec colo sql 'SELECT operation, count(*) AS count FROM activity GROUP BY operation ORDER BY operation'
SCRIPT
chmod +x "$COLO_HOME/cli/colo-stats"
colo --help
colo stats
```

## 本机 TPM 加密

在有可用 TPM 2.0 和 `systemd-creds` 的 Linux 上，以 root 运行：

```sh
printf '换书活动值班表\n' > "$COLO_HOME/rota.txt"
colo seal < "$COLO_HOME/rota.txt" > "$COLO_HOME/rota.tpm"
colo unseal < "$COLO_HOME/rota.tpm" > "$COLO_HOME/rota-open.txt"
```

## 构建与验收

构建使用 Linux Rust 工具链和 C 编译器。端到端测试使用 Python 3 和独立的临时实例。

```sh
cargo fmt --check
cargo test --locked
RUSTFLAGS="-C target-feature=+crt-static" CARGO_TARGET_DIR=target/static cargo build --release --locked --target x86_64-unknown-linux-gnu
install -Dm755 target/static/x86_64-unknown-linux-gnu/release/colo dist/colo-linux-x86_64
dist/colo-linux-x86_64 --help
COLO_BINARY="$PWD/dist/colo-linux-x86_64" python3 tests/acceptance.py
```
