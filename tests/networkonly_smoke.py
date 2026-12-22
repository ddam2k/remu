#!/usr/bin/env python3
"""Exercise a running remud network-only node from its Linux host (requires root)."""

import argparse
import json
import socket
import subprocess
import sys
import uuid
from urllib.error import HTTPError
from urllib.request import Request, urlopen


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default="http://127.0.0.1:8080")
    parser.add_argument("--token-file", required=True)
    parser.add_argument("--underlay-ip", required=True)
    parser.add_argument("--mtu", type=int, default=1370)
    parser.add_argument("--docker-bridge-filter", action="store_true",
                        help="temporarily allow traffic bridged within the test LAN in DOCKER-USER")
    args = parser.parse_args()
    with open(args.token_file) as token_file:
        token = token_file.read().strip()

    def api(path, body=None, expected=200):
        request = Request(args.url + path, headers={"Authorization": "Bearer " + token})
        if body is not None:
            request.add_header("Content-Type", "application/json")
            request.data = json.dumps(body).encode()
        try:
            response = urlopen(request, timeout=15)
        except HTTPError as error:
            response = error
        with response:
            content = response.read()
            if response.code != expected:
                raise AssertionError("{}: {} {}".format(path, response.code, content))
            return json.loads(content) if content else None

    def ip(*arguments):
        subprocess.check_call(["ip", *arguments])

    suffix = uuid.uuid4().hex[:8]
    cluster = "smoke-" + suffix
    namespace = "remu-" + suffix
    host_link, guest_link = "rh" + suffix, "rg" + suffix
    vni = int(suffix[:6], 16) or 1
    network = {"cluster": cluster, "name": cluster, "vni": vni, "mtu": args.mtu,
               "generation": 1, "local": args.underlay_ip, "peers": [],
               "cidr": "10.253.231.0/24", "nat_enabled": True, "gateway_owner": True}
    target = "10.253.231.2"
    rules = []
    server = None
    namespace_created = False
    overlay = None
    firewall_rule = None

    resources = api("/v1/node/resources")
    assert resources["network_only"] and not resources["container_vms"], resources
    assert not any(resources["total"].values()), resources
    assert api("/v1/vms") == []
    api("/v1/vms", {}, expected=409)
    print("PASS network-only admission and resources", flush=True)

    try:
        overlay = api("/v1/node/networks/apply", network)
        print("PASS bridge, VXLAN and TAP creation", flush=True)
        network["generation"] = 2
        assert api("/v1/node/networks/apply", network)["tap"] == overlay["tap"]
        print("PASS overlay reapplication", flush=True)
        if args.docker_bridge_filter:
            bridge = overlay["bridge"]
            firewall_rule = ["DOCKER-USER", "-i", bridge, "-o", bridge,
                             "-m", "physdev", "--physdev-is-bridged", "-j", "ACCEPT"]
            subprocess.check_call(["iptables", "-I", *firewall_rule])
        ip("netns", "add", namespace)
        namespace_created = True
        ip("link", "add", host_link, "type", "veth", "peer", "name", guest_link)
        ip("link", "set", host_link, "master", overlay["bridge"])
        ip("link", "set", host_link, "up")
        ip("link", "set", guest_link, "netns", namespace)
        ip("-n", namespace, "link", "set", "lo", "up")
        # remu derives the LAN guest's Ethernet address from its leased IPv4.
        ip("-n", namespace, "link", "set", guest_link, "address", "02:00:0a:fd:e7:02")
        ip("-n", namespace, "addr", "add", target + "/24", "dev", guest_link)
        ip("-n", namespace, "link", "set", guest_link, "up")
        ip("-n", namespace, "neigh", "replace", "10.253.231.1", "lladdr", "02:ff:00:00:00:01",
           "nud", "permanent", "dev", guest_link)
        ip("-n", namespace, "route", "add", "default", "via", "10.253.231.1")
        server = subprocess.Popen(["ip", "netns", "exec", namespace, sys.executable, "-u", "-c", """
import select
import socket
tcp = socket.socket()
udp = socket.socket(type=socket.SOCK_DGRAM)
tcp.bind(('10.253.231.2', 9876))
udp.bind(('10.253.231.2', 9876))
tcp.listen(1)
print('ready', flush=True)
while True:
    ready, _, _ = select.select([tcp, udp], [], [])
    if tcp in ready:
        client, _ = tcp.accept()
        with client:
            client.sendall(client.recv(1024))
    if udp in ready:
        data, addr = udp.recvfrom(1024)
        udp.sendto(data, addr)
"""], stdout=subprocess.PIPE)
        assert server.stdout.readline().strip() == b"ready", "echo server failed"

        for protocol, kind in (("tcp", socket.SOCK_STREAM), ("udp", socket.SOCK_DGRAM)):
            with socket.socket(type=kind) as probe:
                probe.bind((args.underlay_ip, 0))
                port = probe.getsockname()[1]
            rule = {"cluster": cluster, "name": protocol, "lan": cluster, "generation": 1,
                    "bind_ip": args.underlay_ip, "external_port": port, "protocol": protocol,
                    "targets": [target + ":9876"]}
            rules.append(rule)
            result = api("/v1/node/network-forwards/apply", rule)
            assert result["ready"], result
            with socket.socket(type=kind) as client:
                client.settimeout(10)
                # Ingress deliberately discards loopback clients; use the local underlay IP.
                client.connect((args.underlay_ip, port))
                client.sendall(b"remu")
                response = client.recv(1024)
                assert response == b"remu", response
            print("PASS {} forwarding to isolated LAN guest".format(protocol.upper()), flush=True)
    finally:
        if server is not None:
            server.terminate()
            server.wait()
        if namespace_created:
            subprocess.call(["ip", "netns", "delete", namespace])
        if firewall_rule is not None:
            subprocess.call(["iptables", "-D", *firewall_rule])
        for rule in rules:
            api("/v1/node/network-forwards/delete", {
                "cluster": cluster, "name": rule["name"], "lan": cluster, "generation": 2})
        api("/v1/node/networks/remove", {
            "cluster": cluster, "name": cluster, "vni": vni, "generation": 3}, expected=204)
    print("PASS cleanup", flush=True)


if __name__ == "__main__":
    main()
