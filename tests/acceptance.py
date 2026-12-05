"""End-to-end checks against the Linux CLI using a fresh instance per test."""
import base64
import json
import os
import shutil
import sqlite3
import subprocess
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


class ColoAcceptance(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="colo-acceptance-")
        self.addCleanup(temporary.cleanup)
        self.base = Path(temporary.name)
        self.home = self.base / "memory"
        self.vault = self.home / "vault"
        self.env = {**os.environ, "COLO_HOME": str(self.home)}
        self.colo = os.environ.get("COLO_BINARY") or shutil.which("colo")
        self.assertTrue(self.colo, "set COLO_BINARY to the Linux Native executable")

    def invoke(self, *args):
        return subprocess.run(
            [self.colo, *args], env=self.env, text=True, capture_output=True, timeout=20
        )

    def ok(self, *args):
        result = self.invoke(*args)
        self.assertEqual(result.returncode, 0, (args, result.stdout, result.stderr))
        return result.stdout

    def reject(self, *args):
        result = self.invoke(*args)
        self.assertEqual(result.returncode, 1, (args, result.stdout, result.stderr))
        return result.stderr

    def decoded(self, *args):
        return [json.loads(line) for line in self.ok(*args).splitlines()]

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.home), *args])

    def test_tree_jumps_screens_move_and_retirement(self):
        other = self.base / "override"
        self.assertEqual(self.ok("--home", str(other), "tree"), "/\n")
        self.assertFalse(self.home.exists())
        self.ok("touch", "/换书活动/布置 清单/待确认")
        self.ok("touch", "/公用资料 100%/不要展开/一页")
        self.ok("touch", "/归档/待整理")
        self.ok("touch", "/换书活动/布置 清单/说明")
        content = "第一行\r\n入口设置指示牌 items[0]"
        original = self.vault / "换书活动/布置 清单/说明"
        original.write_bytes(content.encode())
        self.reject("touch", "/换书活动/布置 清单/说明")
        self.assertEqual(original.read_bytes(), content.encode())

        first = self.ok("jump", "/换书活动/公用 100%", "../公用资料 100%").strip()
        backlink = self.ok("jump", "/公用资料 100%/布置清单", "/换书活动/布置 清单").strip()
        self.ok("jump", "/公用资料 100%/活动", "/换书活动")
        self.ok("jump", "/换书活动/还缺资料", "/未出炉")
        self.assertEqual((self.vault / first[1:]).read_text(), "../公用资料 100%\n")
        self.reject("jump", "/换书活动/向外", "../../越界")
        self.reject("jump", "/换书活动/受保护", "/.git/index")
        self.reject("touch", "/../越界")
        self.reject("touch", "/.git/invalid")
        outside = self.base / "outside"
        outside.mkdir()
        (self.vault / "外部").symlink_to(outside, target_is_directory=True)
        self.reject("touch", "/外部/新目录/节点")
        self.assertEqual(list(outside.iterdir()), [])
        (self.vault / "外部").unlink()
        self.assertIn("    2  入口设置指示牌 items[0]", self.ok("read", "/换书活动/布置 清单/说明"))

        self.ok("screen", "set", "当天安排", "open:/换书活动/布置 清单", "min:" + backlink)
        self.reject("screen", "set", "未建", "+/公用资料 100%", "+/missing")
        self.assertNotIn("未建", self.ok("screen"))
        view = self.ok("screen", "当天安排")
        self.assertIn("-> /公用资料 100%", view)
        self.assertIn("[循环]", view)
        self.assertIn("[失效]", view)
        self.assertNotIn("不要展开", view)

        self.reject("mv", "/换书活动", "/公用资料 100%")
        self.ok("mv", "/换书活动", "/归档/换书")
        self.assertIn("[open] /归档/换书/布置 清单", self.ok("screen", "当天安排"))
        self.assertEqual((self.vault / backlink[1:]).read_text(), "/归档/换书/布置 清单\n")
        moved_link = self.vault / "归档/换书/@jump__公用 100%"
        self.assertEqual(moved_link.read_text(), "../../公用资料 100%\n")
        relocated = self.ok("mv", "/归档/换书/@jump__公用 100%", "/归档/@jump__公用 100%").strip()
        self.assertEqual((self.vault / relocated[1:]).read_text(), "../公用资料 100%\n")

        receipt = self.ok("rm", "/归档/换书", "--reason", "换书活动已结束").strip()
        evidence = self.decoded("get", receipt)[0]
        self.assertEqual(evidence["payload"]["reason"], "换书活动已结束")
        self.assertIn({"path": "/归档/换书/布置 清单/说明", "kind": "file", "text": content},
                      evidence["payload"]["entries"])
        self.assertIn("[缺失]", self.ok("screen", "当天安排"))
        self.assertEqual(self.decoded("find", "指示", "--mode", "db", "--scope", "/归档")[0]["id"],
                         receipt)
        self.ok("screen", "rm", "当天安排")

    def test_git_retirement_and_complete_queries_preserve_content(self):
        self.ok("touch", "/活动/正文")
        content = "password=synthetic-example\n" + "段" * 1300 + " items[0] 和尾部\n"
        original = self.vault / "活动/正文"
        original.write_bytes(content.encode())
        binary = b"\x00\xff\xef\xbb\xbf\x80"
        (self.vault / "活动/附件").write_bytes(binary)
        (self.vault / "活动/空目录").mkdir()
        (self.vault / ".gitattributes").write_text("* filter=fixture\n")
        subprocess.run(["git", "-C", str(self.vault), "init", "--quiet"], check=True)
        git_head = (self.vault / ".git/HEAD").read_bytes()
        self.ok("commit", "第一次快照")
        marker = self.base / "filter-ran"
        self.git("config", "filter.fixture.clean", f"touch {marker}; cat")
        extensions = self.home / "cli"
        extensions.mkdir()
        stats = extensions / "colo-stats"
        stats.write_text("#!/bin/sh\nexit 0\n")
        stats.chmod(0o700)
        commit = self.ok("commit", "password=synthetic-commit").strip()
        self.assertFalse(marker.exists())
        self.assertEqual(self.git("show", f"{commit}:vault/活动/正文"), content.encode())
        self.assertEqual(self.git("show", f"{commit}:vault/活动/附件"), binary)
        self.assertEqual(self.git("show", f"{commit}:cli/colo-stats"), stats.read_bytes())
        tree = self.git("ls-tree", "-r", "-z", "--name-only", commit)
        self.assertNotIn("空目录".encode(), tree)
        self.assertNotIn(b"events.db", tree)
        self.assertNotIn(b".git/", tree)
        self.assertEqual((self.vault / ".git/HEAD").read_bytes(), git_head)
        self.git("config", "--unset", "filter.fixture.clean")
        self.assertEqual(self.git("status", "--porcelain", "--untracked-files=no"), b"")
        self.assertEqual(self.decoded("find", "items[0]")[0]["match"], content.splitlines()[1])

        receipt = self.ok("rm", "/活动", "--reason", "api_key=synthetic-reason").strip()
        event = self.decoded("get", receipt)[0]
        self.assertEqual(event["payload"]["reason"], "api_key=synthetic-reason")
        attachments = {entry["path"]: entry for entry in event["payload"]["entries"]}
        self.assertEqual(attachments["/活动/正文"]["text"], content)
        self.assertEqual(base64.b64decode(attachments["/活动/附件"]["base64"]), binary)
        self.assertEqual(self.decoded("find", "尾部", "--mode", "db")[0]["match"], event["content"])
        self.assertEqual(self.decoded("sql", "SELECT content FROM events")[0]["rows"], [[event["content"]]])

        query = ("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<235) "
                 "SELECT i, printf('%1300s', 'x'), X'00FF' FROM n")
        result = self.decoded("sql", query)[0]
        self.assertEqual(len(result["rows"]), 235)
        self.assertEqual(result["rows"][-1], [235, " " * 1299 + "x", {"base64": "AP8="}])
        for statement in ("DELETE FROM events", "WITH x AS (SELECT 1) DELETE FROM events",
                          "ATTACH DATABASE 'bad.db' AS bad", "SELECT load_extension('no.so')",
                          "SELECT 1; CREATE TABLE bad(i)", "SELECT * FROM pragma_table_info('events')"):
            self.reject("sql", statement)

    def test_complete_statistics_and_concurrent_interactions(self):
        runs = 8
        with ThreadPoolExecutor(runs) as pool:
            results = list(pool.map(lambda _: self.invoke("touch", "/unique"), range(runs)))
        self.assertEqual(sum(result.returncode == 0 for result in results), 1)

        paths = [f"/schedule/slot-{index:02}" for index in range(40)]
        for path in paths:
            self.ok("touch", path)
        self.ok("read", *paths)
        for path in paths:
            self.ok("find", path)
        nodes = self.decoded("sql", "SELECT value,count(*) FROM subjects WHERE kind='path' GROUP BY value")[0]
        self.assertEqual(dict(nodes["rows"]), {"/unique": 1, **dict.fromkeys(paths, 3)})
        queries = self.decoded("sql", "SELECT count(*) FROM subjects WHERE kind='query'")[0]
        self.assertEqual(queries["rows"], [[40]])
        simultaneous = self.decoded("sql", """
            SELECT count(*) FROM subjects l JOIN subjects r ON l.tick=r.tick AND l.value<r.value
            WHERE l.kind='path' AND r.kind='path'
        """)[0]
        self.assertEqual(simultaneous["rows"], [[780]])

    def test_local_extensions_and_help(self):
        home = self.base / "自定义 Colo"
        cli = home / "cli"
        cli.mkdir(parents=True)
        stats = cli / "colo-stats"
        stats.write_text(
            "#!/usr/bin/python3\n"
            "import json, os, sys\n"
            "print(json.dumps([os.environ['COLO_HOME'], os.getcwd(), "
            "[os.fsencode(s).hex() for s in sys.argv[1:]]]))\n"
            "sys.exit(23)\n"
        )
        stats.chmod(0o600)
        self.assertNotIn("  stats", self.ok("--home", str(home), "--help"))
        self.reject("--home", str(home), "stats")
        stats.chmod(0o700)
        help_text = self.ok("--home", str(home), "--help")
        self.assertIn("  stats", help_text)
        self.assertNotIn(str(home), help_text)
        args = ["含 空格", "100%", "--option", "", b"\xff"]
        output = subprocess.run(
            [self.colo, "--home", str(home), "stats", *args],
            env=self.env, cwd=self.base, text=True, capture_output=True, timeout=10,
        )
        self.assertEqual(output.returncode, 23, output)
        self.assertEqual(json.loads(output.stdout), [str(home), str(self.base),
                         [os.fsencode(arg).hex() for arg in args]])
        self.assertFalse((home / "events.db").exists())
        self.assertFalse(self.home.exists())

        alias = cli / "colo-alias"
        alias.symlink_to(stats)
        self.assertNotIn("  alias", self.ok("--home", str(home), "--help"))
        self.reject("--home", str(home), "alias")
        self.reject("--home", str(home), "../stats")
        plain = cli / "colo-plain"
        plain.write_text("printf 'shell fallback ran'\n")
        plain.chmod(0o700)
        self.assertNotIn("  plain", self.ok("--home", str(home), "--help"))
        self.reject("--home", str(home), "plain")
        malformed = cli / "colo-malformed"
        malformed.write_bytes(b"\x7fELF\nprintf 'shell fallback ran'\n")
        malformed.chmod(0o700)
        result = self.invoke("--home", str(home), "malformed")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        builtin = cli / "colo-tree"
        builtin.write_text("#!/bin/sh\nexit 44\n")
        builtin.chmod(0o700)
        self.assertEqual(self.ok("--home", str(home), "tree"), "/\n")
        signal = cli / "colo-signal"
        signal.write_text("#!/bin/sh\nkill -TERM $$\n")
        signal.chmod(0o700)
        self.assertEqual(self.invoke("--home", str(home), "signal").returncode, -15)

        not_on_path = self.base / "colo-elsewhere"
        not_on_path.write_text("#!/bin/sh\nexit 11\n")
        not_on_path.chmod(0o700)
        self.env["PATH"] = str(self.base) + ":" + self.env["PATH"]
        self.reject("--home", str(home), "elsewhere")
        stats.unlink()
        self.assertNotIn("  stats", self.ok("--home", str(home), "--help"))
        self.reject("--home", str(home), "stats")

    def test_normal_transaction_failure_restores_working_nodes(self):
        self.ok("touch", "/活动/文件")
        self.ok("jump", "/引用", "/活动/文件")
        self.ok("screen", "set", "日程", "min:/活动")
        text = b"\xef\xbb\xbfabc\r\n"
        safe = self.vault / "活动/文件"
        safe.write_bytes(text)
        safe.chmod(0o700)
        with sqlite3.connect(self.home / "events.db") as db:
            db.executescript("""
              CREATE TABLE parent (id INTEGER PRIMARY KEY);
              CREATE TABLE invalid (id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
              CREATE TRIGGER reject_operation AFTER INSERT ON activity
              WHEN NEW.operation IN ('mv', 'rm')
              BEGIN INSERT INTO invalid VALUES(1); END;
            """)
        self.reject("mv", "/活动", "/其它")
        self.assertFalse((self.vault / "其它").exists())
        self.assertIn("[min] /活动", self.ok("screen", "日程"))
        self.assertEqual((self.vault / "@jump__引用").read_text(), "/活动/文件\n")
        self.reject("rm", "/活动", "--reason", "测试错误回滚")
        self.assertEqual(safe.read_bytes(), text)
        self.assertEqual(safe.stat().st_mode & 0o777, 0o700)
        self.assertEqual(self.decoded("find", "测试错误回滚", "--mode", "db"), [])

    def test_unseal_rejects_unsupported_envelopes_without_opening_instance(self):
        null_key = bytes.fromhex("058469daf6f54324800549da0f8ea2fb")
        for data in (b"", b"not base64", base64.b64encode(null_key + b"fixture")):
            result = subprocess.run([self.colo, "unseal"], input=data, env=self.env,
                                    capture_output=True, timeout=10)
            self.assertEqual(result.returncode, 1)
            self.assertEqual(result.stdout, b"")
            self.assertIn("TPM 2.0".encode(), result.stderr)
        self.assertFalse(self.home.exists())


if __name__ == "__main__":
    unittest.main()
