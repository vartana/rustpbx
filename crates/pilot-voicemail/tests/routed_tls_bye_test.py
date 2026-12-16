"""Check voicemail hangup through a TLS provider that Record-Routes to SIP."""
import re
import secrets
import socket
import ssl
import struct
import subprocess
import tempfile
import time
from pathlib import Path

from local_call_test import Lab, greeting_fixture, port, wait_until

def check(lab):
    host = lab.sip_host
    tls_port = port(socket.SOCK_STREAM, host)
    cert, key = (lab.root / name for name in ("cert.pem", "key.pem"))
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                    "-subj", f"/CN={host}", "-addext", f"subjectAltName=IP:{host}",
                    "-keyout", str(key), "-out", str(cert)], check=True, capture_output=True)
    config = lab.path.read_text().replace("[proxy]\n", f'[proxy]\ntls_port = {tls_port}\nssl_certificate = "{cert}"\nssl_private_key = "{key}"\n')
    config = config.replace(f'inbound_hosts = ["{host}:{lab.carrier_port}"]', f'inbound_hosts = ["{host}"]')
    lab.path.write_text(config)
    lab.start(create_admin=True)
    lab.http("/api/pilot-voicemail/9901/greeting", "PUT", greeting_fixture(430), 204)
    context = ssl.create_default_context(cafile=str(cert))
    with socket.socket() as tcp, socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as rtp:
        tcp.bind((host, 0))
        tcp.settimeout(7)
        tcp.connect((host, tls_port))
        source_port = tcp.getsockname()[1]
        first_hop = f"sip:{host}:{source_port};transport=tls;lr"
        rtp.bind((host, 0))
        rtp_port = rtp.getsockname()[1]
        with context.wrap_socket(tcp, server_hostname=host) as wire, wire.makefile("rb") as reader:
            def receive():
                start = reader.readline().decode().strip()
                assert start, "SIP connection closed"
                headers = []
                while line := reader.readline().decode().strip():
                    headers.append(tuple(map(str.strip, line.split(":", 1))))
                length = next((int(v) for k, v in headers if k.lower() in ("content-length", "l")), 0)
                return start, headers, reader.read(length).decode()

            def send(start, headers, body=""):
                message = "\r\n".join([start, *(f"{k}: {v}" for k,v in headers),
                                       f"Content-Length: {len(body.encode())}", "", body])
                wire.sendall(message.encode())

            def request(method, seq, uri, to_header, specific=(), body=""):
                send(f"{method} {uri} SIP/2.0",
                     [("Via", f"SIP/2.0/TLS {host}:{source_port};branch=z9hG4bK{secrets.token_hex(8)};rport"),
                      ("From", sender), ("To", to_header), ("Call-ID", call_id), ("CSeq", f"{seq} {method}"),
                      ("Max-Forwards", "70"), *specific], body)

            call_id, number = f"{secrets.token_hex(13)}@test.invalid", "14155550197"
            target = f"sip:{number}@{host}:{tls_port};transport=tls"
            sender, recipient = "<sip:4155550199@carrier.test.invalid>;tag=local-carrier", f"<sip:{number}@{host}>"
            # The edge uses TLS, but the provider Contact uses default SIP transport.
            contact = "sip:carrier-media@127.0.0.1:6000"
            second_hop = "sip:127.0.0.2:6050;lr"
            offer = "\r\n".join(["v=0", f"o=- 1 1 IN IP4 {host}", "s=Test call", f"c=IN IP4 {host}",
                                  "t=0 0", f"m=audio {rtp_port} RTP/AVP 0 101", "a=rtpmap:0 PCMU/8000",
                                  "a=rtpmap:101 telephone-event/8000", "a=fmtp:101 0-16","a=sendrecv",""])
            request("INVITE", 7150, target, recipient, [("m", f"<{contact}>"),
                    ("Record-Route", f"<{first_hop}>"), ("Record-Route", f"<{second_hop}>"),
                    ("Privacy", "id"),
                    ("Content-Type", "application/sdp")], offer)
            while True:
                code, headers, answer = receive()
                if code.startswith("SIP/2.0 200"):
                    break
                assert re.match(r"SIP/2.0 1\d\d", code), code
            to = next(v for k,v in headers if k.lower() in ("to", "t"))
            destination = next(v for k,v in headers if k.lower() in ("contact", "m")).split("<")[1].split(">")[0]
            request("ACK", 7150, destination, to)
            media_tuple = (re.search(r"c=IN IP4 (\S+)", answer)[1], int(re.search(r"m=audio (\d+)", answer)[1]))
            for seq in range(180):
                packet = struct.pack("!BBHII", 0x80, 0, seq, seq*160, 712345) + bytes([0xA0,0xB0,0x20,0x30])*40
                rtp.sendto(packet, media_tuple)
                time.sleep(.02)
            request("INFO", 7151, destination, to, [("Content-Type","application/dtmf-relay")], "Signal=#\r\nDuration=160\r\n")
            while True:
                start, bye_headers, _ = receive()
                if start.startswith("BYE "):
                    break
                assert start.startswith("SIP/2.0 200"), start
            assert [v for k,v in bye_headers if k.lower()=="route"] == [f"<{first_hop}>",f"<{second_hop}>"], bye_headers
            expected = f"BYE {contact} SIP/2.0"
            assert start == expected, f"Far-end Contact changed: wanted {expected}, got {start}"
            fields = [(key, value) for key, value in bye_headers
                      if key.lower() in ("via", "from", "to", "call-id", "cseq")]
            send("SIP/2.0 200 OK", fields)
            msg = wait_until(lambda:lab.inbox()["9901"]["messages"],label="saved voicemail")
            assert len(msg) == 1
            assert msg[0]["caller"] is None, msg[0]
            print("Routed TLS BYE preserved the original Contact and both proxy hops, received 200 OK, and saved 9901's message.")

if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="rustpbx-routed-tls-") as tmp:
        lab = Lab(Path(tmp))
        try:
            check(lab)
        except Exception:
            if lab.log.is_file():
                print("\n".join(lab.log.read_text().splitlines()[-14:]))
            raise
        finally:
            lab.close()
