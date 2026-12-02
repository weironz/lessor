import copy
import json
import shlex
import tempfile
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import installer_hook
from boot_state import JobHandler, JobServer
from render import render

EXAMPLE = Path(__file__).parent


@contextmanager
def local_server(stage):
    with JobServer(("127.0.0.1", 0), JobHandler) as server:
        server.tokens = json.loads((stage / "private/tokens.json").read_text())
        server.jobs = stage / "tftp/grub/jobs"
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


def post(server, job, action, token):
    endpoint = f"http://127.0.0.1:{server.server_port}/pxe-state/{job}/{action}"
    request = Request(endpoint, method="POST", headers={"Authorization": f"Bearer {token}"})
    try:
        with urlopen(request, timeout=3) as response:
            return response.status
    except HTTPError as error:
        return error.code


class BatchTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.stage = Path(temp.name) / "stage"
        self.site = json.loads((EXAMPLE / "site.example.json").read_text())

    def test_generates_48_isolated_jobs_and_exact_disk_selectors(self):
        self.site.update(poolStart="198.51.100.100", poolEnd="198.51.100.195")
        self.site["machines"] = [
            {
                "mac": f"02:00:00:00:00:{i:02x}",
                "diskSerial": f"disk-{i:02x}",
                "config": f"b300-0{1 + i % 2}.example.json",
            }
            for i in range(1, 49)
        ]
        render(self.site, self.stage, EXAMPLE)
        grub = self.stage / "tftp/grub"
        menu = (grub / "grub.cfg").read_text()
        tokens = json.loads((self.stage / "private/tokens.json").read_text())
        seeds = list((self.stage / "http/seeds").iterdir())
        self.assertEqual(len(seeds), 48)
        self.assertEqual(len(set(tokens.values())), 48)
        for machine in self.site["machines"]:
            mac = machine["mac"]
            job = mac.replace(":", "")
            rules = (grub / f"jobs/{job}.cfg").read_text()
            seed_id = rules.split("/seeds/")[1].split("/")[0]
            data = (self.stage / f"http/seeds/{seed_id}/user-data").read_text()
            install = json.loads(data.split("\n", 1)[1])["autoinstall"]
            serial = machine["diskSerial"]
            self.assertIn(f'"{mac}"', menu)
            self.assertTrue(rules.startswith("# pending"))
            self.assertEqual(install["storage"]["layout"]["match"], {"serial": serial})
            expected = json.loads((EXAMPLE / machine["config"]).read_text())["identity"]
            self.assertEqual(install["identity"], expected)
            for cmd, action in [(install["early-commands"][0], "claim"), (install["late-commands"][-1], "complete")]:
                args = shlex.split(cmd)
                compile(args[2], "generated installer hook", "exec")
                self.assertEqual(args[3], action)
                self.assertEqual(args[5:], [tokens[job], mac, serial])
        with self.assertRaises(FileExistsError):
            render(self.site, self.stage, EXAMPLE)
        with local_server(self.stage) as server, ThreadPoolExecutor(24) as pool:
            statuses = list(pool.map(lambda job: post(server, job, "claim", tokens[job]), tokens))
            self.assertEqual(statuses, [204] * 48)

    def test_rejects_duplicate_macs_wildcards_and_insufficient_pool(self):
        for field, value in [("mac", self.site["machines"][0]["mac"]), ("diskSerial", "disk-*")]:
            site = copy.deepcopy(self.site)
            site["machines"][1][field] = value
            with self.assertRaises(ValueError):
                render(site, self.stage, EXAMPLE)
        self.site["poolEnd"] = self.site["poolStart"]
        with self.assertRaisesRegex(ValueError, "pool"):
            render(self.site, self.stage, EXAMPLE)
        self.assertFalse(self.stage.exists())

    def test_only_one_claim_and_completion_survives_restart(self):
        render(self.site, self.stage, EXAMPLE)
        job = "020000000031"
        other = "020000000032"
        with local_server(self.stage) as server:
            token = server.tokens[job]
            self.assertEqual(post(server, job, "claim", server.tokens[other]), 403)
            self.assertEqual(post(server, job, "complete", token), 409)
            with ThreadPoolExecutor(2) as pool:
                responses = list(pool.map(lambda _: post(server, job, "claim", token), range(2)))
            self.assertEqual(sorted(responses), [204, 409])
            self.assertEqual((server.jobs / f"{job}.cfg").read_text(), "# running\nexit\n")
        with local_server(self.stage) as server:
            self.assertEqual(post(server, job, "claim", token), 409)
            self.assertEqual(post(server, job, "complete", token), 204)
            self.assertEqual(post(server, job, "complete", token), 204)
            self.assertEqual(post(server, job, "claim", token), 409)
            self.assertEqual((server.jobs / f"{job}.cfg").read_text(), "# completed\nexit\n")
            self.assertTrue((server.jobs / f"{other}.cfg").read_text().startswith("# pending"))

    def test_installer_refuses_missing_or_ambiguous_hardware(self):
        mac, serial = "02:00:00:00:00:31", "TEST-01"
        with tempfile.TemporaryDirectory() as tmp:
            address = Path(tmp) / "address"
            address.write_text(mac + "\n")
            devices = json.dumps({"blockdevices": [{"path": "/dev/sda", "type": "disk"}, {"path": "/dev/sdb", "type": "disk"}]})
            with patch("installer_hook.Path.glob", return_value=[address]), patch("subprocess.run"):
                for props in [("ID_SERIAL=other", "ID_SERIAL=other"), (f"ID_SERIAL={serial}", f"ID_SERIAL={serial}")]:
                    with patch("subprocess.check_output", side_effect=[devices, *props]):
                        with self.assertRaisesRegex(SystemExit, "Expected one disk"):
                            installer_hook.verify_target(mac, serial)
                with patch("subprocess.check_output", side_effect=[devices, f"ID_SERIAL={serial}", "ID_SERIAL=other"]):
                    installer_hook.verify_target(mac, serial)
                with self.assertRaisesRegex(SystemExit, "NIC"):
                    installer_hook.verify_target("02:00:00:00:00:00", serial)


if __name__ == "__main__":
    unittest.main()
