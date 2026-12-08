"""Verify that closing a controlling PTY leaves the original managed scope alive."""

import json
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import tempfile


def main(bin_dir):
    binary = str(bin_dir / "agent-proc")
    fixture = str(bin_dir / "agent-proc-fixture")
    with tempfile.TemporaryDirectory(prefix="aps-pty-") as project:
        env = dict(os.environ, AGENT_PROC_STATE_DIR=f"{project}/state",
                   AGENT_PROC_RUNTIME_DIR=f"{project}/runtime")

        def cli(*args):
            out = subprocess.check_output([binary, *args, "--json"], cwd=project, env=env, timeout=30)
            return json.loads(out)

        def root_identity(scope):
            detail = cli("inspect", scope, "--refresh")
            assert detail["process_status"] == "RUNNING", detail
            pid = detail["root_pid"]
            start = next(m["start_time"] for m in detail["members"] if m["pid"] == pid)
            assert start is not None, detail
            return pid, start

        shell, master = pty.fork()
        if shell == 0:
            os.chdir(project)
            # 保持啟動端 shell 附著於 slave。只有外部觀測端會關閉 master。
            script = ('"$1" ensure pty-probe --surface managed --json -- "$2" '
                      '--exit-after-secs 120 > start.json && echo READY && read line')
            os.execve("/bin/sh", ["sh", "-c", script, "sh", binary, fixture], env)

        result = Path(project, "start.json")
        scope = None
        try:
            assert select.select([master], [], [], 30)[0], "terminal startup timed out"
            with os.fdopen(os.dup(master), "rb", buffering=0) as terminal:
                assert terminal.readline().strip() == b"READY", result.read_text()
            scope = json.loads(result.read_text())["scope_id"]
            daemon = cli("daemon", "status")["pid"]
            before = root_identity(scope)
            assert os.getsid(daemon) == daemon and os.getsid(before[0]) != os.getsid(shell)
            os.close(master)
            master = None
            # 由真正的 tty hangup 結束呼叫端；不向 shell、服務或 daemon 送信號。
            _, status = os.waitpid(shell, 0)
            assert os.WIFSIGNALED(status) or os.WIFEXITED(status)
            assert cli("daemon", "status")["pid"] == daemon
            assert root_identity(scope) == before
            print(f"shell {shell} exited; daemon {daemon} and root {before} survived PTY hangup")
        finally:
            if master is not None:
                os.close(master)
            if scope is None and result.is_file():
                try:
                    scope = json.loads(result.read_text()).get("scope_id")
                except ValueError:
                    pass
            try:
                if scope:
                    assert cli("stop", scope)["cleanup"]["complete"]
            finally:
                if cli("daemon", "status")["running"]:
                    assert not cli("daemon", "stop")["running"]


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
