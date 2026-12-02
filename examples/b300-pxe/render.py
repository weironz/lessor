"""Generate one lessord scope and per-MAC Ubuntu PXE install jobs."""

import argparse
import ipaddress
import json
import re
import secrets
import shlex
from pathlib import Path


def read_machines(site, base):
    machines = {}
    if not isinstance(site["machines"], list) or not site["machines"]:
        raise ValueError("machines must be a non-empty array")
    for machine in site["machines"]:
        raw_mac = machine["mac"]
        if not isinstance(raw_mac, str):
            raise ValueError("mac must be a string")
        mac = raw_mac.lower()
        if (
            not re.fullmatch(r"(?:[0-9a-f]{2}:){5}[0-9a-f]{2}", mac)
            or int(mac[:2], 16) & 1
            or mac == "00:00:00:00:00:00"
        ):
            raise ValueError(f"{mac}: expected the individual PXE NIC MAC")
        if mac in machines:
            raise ValueError(f"{mac}: duplicate MAC")
        serial = machine["diskSerial"]
        if not re.fullmatch(r"[A-Za-z0-9._+:-]+", serial):
            raise ValueError(f"{mac}: diskSerial must be the exact udev ID_SERIAL without wildcards")
        config = json.loads((base / machine["config"]).read_text(encoding="utf-8-sig"))
        if not isinstance(config, dict) or config.get("version") != 1 or "storage" in config:
            raise ValueError(f"{mac}: expected a version 1 autoinstall object without storage")
        for name in ("early-commands", "late-commands"):
            if not isinstance(config.get(name, []), list):
                raise ValueError(f"{mac}: {name} must be an array")
        machines[mac] = (serial, config)
    return machines


def render(site, out, base):
    machines = read_machines(site, base)
    server = ipaddress.IPv4Address(site["server"])
    subnet = ipaddress.IPv4Network(site["subnet"])
    gateway, first, last = (
        ipaddress.IPv4Address(site[key]) for key in ("gateway", "poolStart", "poolEnd")
    )
    for ip in (gateway, first, last):
        if ip not in subnet or ip in (subnet.network_address, subnet.broadcast_address):
            raise ValueError(f"{ip} is not a host address in {subnet}")
    if int(last) - int(first) + 1 < len(machines):
        raise ValueError("pool is smaller than the install batch")
    if any(first <= addr <= last for addr in (gateway, server)):
        raise ValueError("exclude the server and gateway from the address pool")
    relay = site["viaRelay"]
    if not isinstance(relay, bool) or relay != (server not in subnet):
        raise ValueError("for this example, use viaRelay=true across subnets or false on-link")
    iface = site["interface"].strip()
    if not iface:
        raise ValueError("set interface to the Linux interface carrying the DHCP traffic")
    scope = {
        "id": 1, "name": "B300 PXE test", "enabled": True,
        "subnet": str(subnet.network_address), "prefix": subnet.prefixlen,
        "pools": [{"start": str(first), "end": str(last)}],
        "exclusions": [], "reservations": [], "router": str(gateway),
        "dns": [str(ipaddress.IPv4Address(ip)) for ip in site["dns"]],
        "viaRelay": relay, "leaseSecs": 3600, "offerSecs": 30,
        "declineQuarantineSecs": 3600,
        "boot": {"filename": "bootx64.efi", "serverName": str(server), "nextServer": str(server)},
    }
    dhcp_config = {
        "listeners": [{"serverIp": str(server), "iface": iface}],
        "scopes": [scope],
        "discovery": {"mode": "disabled", "intervalSecs": 900},
    }
    hook = Path(__file__).with_name("installer_hook.py").read_text(encoding="utf-8")
    # An existing stage may contain completed or in-progress jobs.
    out.mkdir(parents=True, exist_ok=False)
    grub = out / "tftp" / "grub"
    job_dir = grub / "jobs"
    job_dir.mkdir(parents=True)
    seeds = out / "http" / "seeds"
    seeds.mkdir(parents=True)
    manifest = out / "private"
    manifest.mkdir(mode=0o700)
    source = f"http://{server}:8081"
    menu = []
    tokens = {}
    for mac, (serial, config) in machines.items():
        job = mac.replace(":", "")
        seed_path = secrets.token_hex(24)
        token = secrets.token_hex(32)
        tokens[job] = token
        endpoint = f"{source}/pxe-state/{job}"
        claim = shlex.join(["python3", "-c", hook, "claim", endpoint, token, mac, serial])
        complete = shlex.join(["python3", "-c", hook, "complete", endpoint, token, mac, serial])
        config["early-commands"] = [claim, *config.get("early-commands", [])]
        config["late-commands"] = [*config.get("late-commands", []), complete]
        config["storage"] = {"layout": {"name": "direct", "match": {"serial": serial}}}
        directory = seeds / seed_path
        directory.mkdir()
        (directory / "meta-data").write_text(f"instance-id: b300-{job}-{seed_path}\n", encoding="ascii")
        (directory / "user-data").write_text(
            "#cloud-config\n" + json.dumps({"autoinstall": config}, indent=2) + "\n", encoding="utf-8"
        )
        (job_dir / f"{job}.cfg").write_text(
            f"""# pending
set default=0
set timeout=5
menuentry 'Install Ubuntu on {mac}' {{
    linux /vmlinuz ip=dhcp iso-url={source}/ubuntu.iso autoinstall 'ds=nocloud;s={source}/seeds/{seed_path}/' ---
    initrd /initrd
}}
menuentry 'Return to firmware' {{
    exit
}}
""", encoding="ascii")
        menu.extend([
            f'if [ "$net_default_mac" = "{mac}" ]; then',
            f"    configfile (tftp,{server})/grub/jobs/{job}.cfg",
            "fi",
        ])
    menu.append("exit")
    (manifest / "tokens.json").write_text(json.dumps(tokens), encoding="ascii")
    (out / "lessor.json").write_text(json.dumps(dhcp_config, indent=2) + "\n", encoding="utf-8")
    (grub / "grub.cfg").write_text("\n".join(menu) + "\n", encoding="ascii")
    (out / ".env").write_bytes(f"PXE_SERVER={server}\n".encode("ascii"))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("site", type=Path, help="copy of site.example.json with site values")
    parser.add_argument("out", type=Path, help="new staging directory")
    args = parser.parse_args()
    try:
        render(json.loads(args.site.read_text(encoding="utf-8-sig")), args.out, args.site.parent)
    except (OSError, KeyError, TypeError, ValueError) as error:
        parser.exit(1, f"{error}\n")
