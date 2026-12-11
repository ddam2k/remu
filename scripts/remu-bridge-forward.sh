#!/bin/sh
set -eu

interface_pattern=${1:?usage: remu-bridge-forward.sh INTERFACE_PATTERN}

# br_netfilter sends bridged IPv4 packets through the host's FORWARD chain.
# Docker may set that chain's default policy to DROP, so allow only traffic
# between remu overlay interfaces before the Docker rules are evaluated.
if ! iptables -C FORWARD -i "$interface_pattern" -o "$interface_pattern" -j ACCEPT 2>/dev/null; then
    iptables -I FORWARD 1 -i "$interface_pattern" -o "$interface_pattern" -j ACCEPT
fi
