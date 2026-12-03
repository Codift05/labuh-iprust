#!/usr/bin/env python3
"""A throwaway usbmuxd stand-in for testing the M1 spike without an iPhone.

It speaks just enough of the usbmuxd wire protocol to exercise the paths the
spike takes before it ever reaches the device: framing, ListDevices, the
USB-versus-network filter, multiple devices, and a missing pair record.

Wire format, read from idevice 0.1.68 src/usbmuxd/raw_packet.rs:
    header: size u32le (includes the 16 header bytes), version u32le,
            message u32le, tag u32le
    body:   XML plist
The client sends version=1 (XML) and message=8 (PLIST).

Usage: mock_usbmuxd.py --scenario {empty,network-only,two-usb,usb-no-pair} [--port 0]
It prints the port it bound to on the first line of stdout, then serves until
killed. It never touches a real device and never writes to disk.
"""

import argparse
import plistlib
import socket
import struct
import sys
import threading

HEADER = struct.Struct("<IIII")
XML_PLIST_VERSION = 1
PLIST_MESSAGE_TYPE = 8


def usb_device(device_id, udid):
    return {
        "DeviceID": device_id,
        "Properties": {
            "ConnectionType": "USB",
            "SerialNumber": udid,
        },
    }


def network_device(device_id, udid):
    # AF_INET (2) in byte 1, then the IPv4 octets at offset 4, padded to 16.
    addr = bytes([0x10, 2, 0, 0, 192, 168, 1, 50]) + bytes(8)
    return {
        "DeviceID": device_id,
        "Properties": {
            "ConnectionType": "Network",
            "SerialNumber": udid,
            "NetworkAddress": addr,
        },
    }


SCENARIOS = {
    "empty": [],
    "network-only": [network_device(7, "00008110-NETWORKONLY")],
    "two-usb": [usb_device(3, "00008110-FIRSTDEVICE"), usb_device(4, "00008110-SECONDDEVICE")],
    "usb-no-pair": [usb_device(3, "00008110-001234567890ABCD")],
}


def read_packet(conn):
    header = b""
    while len(header) < HEADER.size:
        chunk = conn.recv(HEADER.size - len(header))
        if not chunk:
            return None
        header += chunk
    size, _version, _message, tag = HEADER.unpack(header)
    body = b""
    while len(body) < size - HEADER.size:
        chunk = conn.recv(size - HEADER.size - len(body))
        if not chunk:
            return None
        body += chunk
    return tag, plistlib.loads(body)


def write_packet(conn, tag, payload):
    body = plistlib.dumps(payload, fmt=plistlib.FMT_XML)
    conn.sendall(HEADER.pack(len(body) + HEADER.size, XML_PLIST_VERSION, PLIST_MESSAGE_TYPE, tag))
    conn.sendall(body)


def handle(conn, devices):
    with conn:
        while True:
            packet = read_packet(conn)
            if packet is None:
                return
            tag, request = packet
            kind = request.get("MessageType")
            if kind == "ListDevices":
                write_packet(conn, tag, {"DeviceList": devices})
            elif kind == "ReadPairRecord":
                # usbmuxd answers with an error number when it holds no record.
                write_packet(conn, tag, {"Number": 11})
            elif kind == "ReadBUID":
                write_packet(conn, tag, {"BUID": "11111111-2222-3333-4444-555555555555"})
            else:
                # Anything else means the spike got further than this mock can
                # follow; say so loudly instead of pretending to be a device.
                print(f"mock: unhandled {kind!r}", file=sys.stderr, flush=True)
                write_packet(conn, tag, {"Number": 1})
                return


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--scenario", choices=sorted(SCENARIOS), required=True)
    parser.add_argument("--port", type=int, default=0)
    args = parser.parse_args()

    devices = SCENARIOS[args.scenario]
    server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("127.0.0.1", args.port))
    server.listen(8)
    print(server.getsockname()[1], flush=True)

    while True:
        conn, _ = server.accept()
        threading.Thread(target=handle, args=(conn, devices), daemon=True).start()


if __name__ == "__main__":
    main()
