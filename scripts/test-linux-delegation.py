"""Check the production Linux boundary under a delegated or non-delegated systemd unit."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bin_dir", type=Path)
    parser.add_argument("expected", choices=["LINUX_CGROUP", "PROCESS_GROUP"])
    args = parser.parse_args()
    binary = args.bin_dir.resolve() / "agent-proc"
    fixture = binary.with_name("agent-proc-fixture")
    with tempfile.TemporaryDirectory(prefix="aps-delegation-") as project:
        env = dict(os.environ, AGENT_PROC_STATE_DIR=f"{project}/state",
                   AGENT_PROC_RUNTIME_DIR=f"{project}/runtime")

        def cli(*argv):
            out = subprocess.check_output([binary, *argv], cwd=project, env=env, timeout=30)
            return json.loads(out)

        scope = None
        try:
            report = cli("ensure", "fixture", "--json", "--surface", "managed", "--",
                         str(fixture), "--exit-after-secs", "90")
            scope = report["scope_id"]
            assert report["result"] == "STARTED", report
            boundary = report["boundary_reference"]
            assert boundary["kind"] == args.expected, report
            info = cli("inspect", scope, "--json")
            pid = info["root_pid"]
            if args.expected == "LINUX_CGROUP":
                members = (Path(boundary["path"]) / "cgroup.procs").read_text().splitlines()
                assert str(pid) in members, (pid, members)
            else:
                assert os.getpgid(pid) == boundary["pgid"], boundary
            policy = cli("doctor", "--json")["logind"]
            if policy["kill_user_processes"] is not False:
                assert policy["warning"] == report["persistence_warning"] == "PERSISTENCE_UNVERIFIED"
            print(json.dumps({"boundary": boundary["kind"], "logind": policy}))
        finally:
            try:
                if scope is not None:
                    assert cli("stop", scope, "--json")["cleanup"]["complete"]
            finally:
                assert not cli("daemon", "stop", "--json")["running"]


if __name__ == "__main__":
    main()
