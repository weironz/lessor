"""Verify the physical machine and claim or finish its install job."""

import json
import subprocess
import sys
import time
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen


def verify_target(mac, serial):
    addresses = {p.read_text().strip().lower() for p in Path("/sys/class/net").glob("*/address")}
    if mac not in addresses:
        raise SystemExit(f"Expected PXE NIC {mac} is absent")

    subprocess.run(["udevadm", "settle", "--timeout=30"], check=True)
    devices = json.loads(subprocess.check_output(["lsblk", "--json", "--nodeps", "--output", "PATH,TYPE"]))
    matches = []
    for disk in devices["blockdevices"]:
        if disk["type"] != "disk":
            continue
        props = subprocess.check_output(
            ["udevadm", "info", "--query=property", "--name", disk["path"]], text=True
        ).splitlines()
        if f"ID_SERIAL={serial}" in props:
            matches.append(disk["path"])
    if len(matches) != 1:
        raise SystemExit(f"Expected one disk with ID_SERIAL={serial}, found {len(matches)}")


def notify(action, endpoint, token):
    request = Request(
        f"{endpoint}/{action}", method="POST", headers={"Authorization": f"Bearer {token}"}
    )
    # Completion is idempotent. A claim with a lost response stops before writing;
    # the operator can then determine whether the job should be retried.
    attempts = 3 if action == "complete" else 1
    for attempt in range(attempts):
        try:
            with urlopen(request, timeout=10) as response:
                if response.status != 204:
                    raise SystemExit(f"Unexpected installer job response: {response.status}")
            return
        except HTTPError as error:
            if error.code < 500 or attempt + 1 == attempts:
                raise SystemExit(f"Install job {action} rejected: HTTP {error.code}") from None
        except (URLError, TimeoutError):
            if attempt + 1 == attempts:
                raise SystemExit(f"Install job {action} was not acknowledged") from None
        time.sleep(2)


if __name__ == "__main__":
    action, endpoint, token, mac, serial = sys.argv[1:]
    if action == "claim":
        verify_target(mac, serial)
    notify(action, endpoint, token)
