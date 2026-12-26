"""Run the test server in its own session and expose only probe events."""

import re
import signal
import subprocess

server = subprocess.Popen(
    ["smbd", "--foreground", "--no-process-group", "--debug-stdout", "-s", "/probe/smb.conf"],
    start_new_session=True,
    stdout=subprocess.PIPE,
    stderr=subprocess.STDOUT,
    text=True,
    errors="replace",
)
eof = False
fatal = False
for line in server.stdout:
    if "waiting for connections" in line:
        print("waiting for connections", flush=True)
    if "smbd_do_qfilepathinfo:" in line:
        level = re.search(r"level=[0-9]+", line)
        if level:
            print(level.group())
    if "Server exit (EOF on stdin)" in line:
        eof = True
    if "PANIC" in line:
        fatal = True

# smbd signals its own process group on shutdown. A signal alone does
# not certify shutdown. Require the explicit EOF event from smbd too.
code = server.wait(timeout=3)
if fatal or not eof or code not in (0, -signal.SIGTERM):
    raise SystemExit(f"Unexpected smbd exit {code}, EOF={eof}, panic={fatal}")
print("server received EOF")
