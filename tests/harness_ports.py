"""Ports for bootstrap harnesses, whose servers listen on a port fixed in advance.

A port from bind(0) is in the kernel's ephemeral range (Linux 32768+, macOS
49152+), where the concurrent test suite's own bind(0) calls and outbound
connections are handed ports too: one can take a reserved port between the
reservation and the server binding it. Nothing is handed a port below that
range unless it asks for the number, so these come from there, clear of the
stack engine's own ranges (10000-28480). Each harness has a range of its own,
as they run at the same time.
"""
import random
import socket

CODEX = range(28500, 30500)
OPENCODE = range(30500, 32500)


def free_ports(ports, count):
    chosen = []
    for port in random.sample(ports, len(ports)):
        if available(port):
            chosen.append(port)
            if len(chosen) == count:
                return chosen
    raise RuntimeError(f"fewer than {count} free ports in {ports}")


def available(port):
    # No SO_REUSEADDR: a port with a connection still in TIME_WAIT is not free.
    try:
        for address in ("0.0.0.0", "127.0.0.1"):
            with socket.socket() as sock:
                sock.bind((address, port))
        return True
    except OSError:
        return False
