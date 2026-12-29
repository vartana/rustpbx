#!/usr/bin/env python3
"""Run local SIP calls and exercise the inbox against an isolated RustPBX."""

import array
import http.cookiejar
import io
import ipaddress
import json
import math
import os
from pathlib import Path
import re
import runpy
import secrets
import shutil
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
import wave

REPO = Path(__file__).resolve().parents[3]
BINARY = Path(os.environ.get("VOICEMAIL_TEST_BINARY", REPO / "target/debug/pilot-voicemail")).resolve()
IDENTITIES = ("9910", "9901", "9902")
RATE = 8000


def port(kind, host="127.0.0.1"):
    with socket.socket(socket.AF_INET, kind) as sock:
        sock.bind((host, 0))
        return sock.getsockname()[1]


def wait_until(check, timeout=10, label="expected event"):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.06)
    raise AssertionError(f"Timed out waiting for {label}")


def tone_energy(samples, rate, frequency):
    real = sum(value * math.cos(2 * math.pi * frequency * t / rate) for t, value in enumerate(samples))
    imag = sum(value * math.sin(2 * math.pi * frequency * t / rate) for t, value in enumerate(samples))
    return real ** 2 + imag ** 2


def run_process(args, cwd, log, env_overrides=None):
    with log.open("ab") as output:
        env = {**os.environ, "RUST_LOG": "warn,rustpbx::call::app::queue=debug,rustpbx::proxy::proxy_call::sip_session::session=info,pilot_voicemail=info"}
        for key, value in (env_overrides or {}).items():
            if value is None:
                env.pop(key, None)
            else:
                env[key] = value
        return subprocess.Popen(args, cwd=cwd, stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT, env=env)


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


class Phone:
    def __init__(self, run, name, password, use_srtp=True, local_port=None, pattern=None, tone_hz=620,
                 audio_wav=None):
        self.run = run
        self.name = name
        self.directory = run.root / f"phone-{name}-{secrets.token_hex(3)}"
        self.directory.mkdir(mode=0o700)
        self.log = self.directory / "events.log"
        self.rx = self.directory / "received.wav"
        self.tx = self.directory / "sent.wav"
        if audio_wav is not None:
            # Real STT tests pass a complete narrowband WAV; the tone fixture
            # remains the default for every existing local call test.
            with wave.open(io.BytesIO(audio_wav), "rb") as sound:
                assert (sound.getnchannels(), sound.getsampwidth(), sound.getframerate()) == (1, 2, RATE), (
                    "caller speech must be 8 kHz mono 16-bit WAV"
                )
            self.tx.write_bytes(audio_wav)
        else:
            with wave.open(str(self.tx), "wb") as sound:
                sound.setparams((1, 2, RATE, 0, "NONE", "not compressed"))
                samples = array.array("h", (int(5500 * math.sin(2 * math.pi * tone_hz * n / RATE)) for n in range(RATE)))
                # Each character supplies one second of caller audio.
                for frame in pattern or "T" * 24:
                    sound.writeframes(samples.tobytes() if frame == "T" else bytes(RATE * 2))
        self.controls = port(socket.SOCK_STREAM)
        listen = local_port or port(socket.SOCK_DGRAM, run.sip_host)
        account = f"<sip:{name}@{run.sip_host}:{run.sip_port};transport=udp>;answermode=manual;audio_codecs=PCMU/8000/1"
        if password:
            account += f";auth_user={name};auth_pass={password};regint=60"
        else:
            account += f';regint=0;outbound="sip:{run.sip_host}:{run.sip_port};transport=udp;lr"'
        self.dial_host = f"{run.sip_host}:{run.sip_port}" if password else "carrier-delivery.invalid"
        if use_srtp:
            account += ";mediaenc=srtp-mand"
        with open(self.directory / "accounts", "w", opener=lambda path, flags: os.open(path, flags, 0o600)) as out:
            out.write(account + "\n")
        (self.directory / "config").write_text(f"""module_path {run.modules}
audio_path {run.audio_path}
sip_listen {run.sip_host}:{listen}
audio_source aufile,{self.tx}
audio_player aufile,{self.rx}
audio_alert aufile,{self.directory / 'alerts.wav'}
ctrl_tcp_listen 127.0.0.1:{self.controls}
module g711.so
module srtp.so
module aufile.so
module_app menu.so
module_app account.so
module_app ctrl_tcp.so
""")
        args = ["baresip", "-4", "-c", "-T", "-f", str(self.directory)]
        if os.environ.get("VOICEMAIL_TEST_SIP_TRACE"):
            args += ["-s", "-v"]
        self.process = run_process(args, run.root, self.log)
        run.phones.append(self)
        self.connection = wait_until(self.connect, label=f"{name} control socket")
        self.reader = self.connection.makefile("rb")
        if password:
            wait_until(lambda: re.search("200 OK.*binding|successfully registered", self.events(), re.I),
                       label=f"{name} registration")

    def connect(self):
        try:
            return socket.create_connection(("127.0.0.1", self.controls), timeout=0.3)
        except OSError:
            return None

    def events(self, offset=0):
        return self.log.read_text(errors="replace")[offset:]

    def command(self, command, params=None):
        token = secrets.token_hex(6)
        request = {"command": command, "token": token}
        if params is not None:
            request["params"] = params
        data = json.dumps(request).encode()
        self.connection.settimeout(4)
        self.connection.sendall(str(len(data)).encode() + b":" + data + b",")
        while True:
            size = bytearray()
            while (byte := self.reader.read(1)) != b":":
                if not byte:
                    raise EOFError(f"{self.name} control disconnected")
                size.extend(byte)
            response = json.loads(self.reader.read(int(size)))
            assert self.reader.read(1) == b","
            if response.get("response") and response.get("token") == token:
                assert response.get("ok"), f"{self.name}: {command}: {response.get('data')}"
                return

    def dial(self, number):
        self.command("dial", f"sip:{number}@{self.dial_host}")

    def close(self):
        if self.process.poll() is None:
            if hasattr(self, "reader"):
                self.reader.close()
                self.connection.close()
            stop(self.process)


class Lab:
    def __init__(self, root):
        self.root = root
        self.phones = []
        self.process = None
        self.log = root / "pbx.log"
        # Baresip excludes loopback transport interfaces. Pick a private
        # address on this machine without sending any network packet.
        self.sip_host = os.environ.get("VOICEMAIL_TEST_SIP_HOST")
        if not self.sip_host and shutil.which("ipconfig"):
            local = subprocess.run(["ipconfig", "getifaddr", "en0"], capture_output=True, text=True)
            self.sip_host = local.stdout.strip()
        if not self.sip_host:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
                probe.connect(("192.0.2.1", 9))
                self.sip_host = probe.getsockname()[0]
        host = ipaddress.ip_address(self.sip_host)
        assert host.is_private and not host.is_loopback, "Expected a local private SIP address"
        self.sip_port = port(socket.SOCK_DGRAM, self.sip_host)
        self.carrier_port = port(socket.SOCK_DGRAM, self.sip_host)
        self.http_port = port(socket.SOCK_STREAM)
        self.base = f"http://127.0.0.1:{self.http_port}"
        self.password = secrets.token_urlsafe(18)
        self.modules = Path(os.environ.get("BARESIP_MODULES", "/opt/homebrew/opt/baresip/lib/baresip/modules"))
        self.audio_path = Path(os.environ.get("BARESIP_AUDIO", "/opt/homebrew/share/baresip"))
        self.path = self.root / "config.toml"
        users = "\n".join(
            f'    {{ id = {name}, username = "{name}", password = "{self.password}" }},' for name in IDENTITIES
        )
        locator = 'type = "memory"'
        if os.environ.get("VOICEMAIL_TEST_DATABASE_LOCATOR"):
            locator = f'type = "database"\nurl = "sqlite://{root}/registrations.sqlite3?mode=rwc"'
        self.path.write_text(f'''
http_addr = "127.0.0.1:{self.http_port}"
log_level = "warn,rustpbx::call::app::queue=debug,rustpbx::proxy::proxy_call::sip_session=info,pilot_voicemail=info"
database_url = "sqlite://{root}/local.sqlite3?mode=rwc"
external_ip = "{self.sip_host}"
sip_external_ip = "{self.sip_host}"

[proxy]
addr = "{self.sip_host}"
udp_port = {self.sip_port}
realms = ["{self.sip_host}"]
acl_rules = ["allow {self.sip_host}", "deny all"]
modules = ["acl", "auth", "registrar", "call"]
addons = ["pilot_voicemail"]
media_proxy = "all"

[proxy.trunks.local_carrier]
dest = "sip:{self.sip_host}:{self.carrier_port}"
direction = "inbound"
inbound_hosts = ["{self.sip_host}:{self.carrier_port}"]
incoming_to_user_prefix = "^1?415555019[78]$"

[[proxy.routes]]
name = "synthetic carrier DID to 9901"
source_trunks = ["local_carrier"]

[proxy.routes.match]
"to.user" = "^1?4155550197$"

[proxy.routes.rewrite]
"to.user" = "9901"
"to.host" = "{self.sip_host}"

[[proxy.user_backends]]
type = "memory"
users = [
{users}
]

[proxy.locator]
{locator}

[addons.pilot_voicemail]
storage_dir = "{root}/mail"
group_extension = "9899"

[addons.pilot_voicemail.group_inbound]
trunk = "local_carrier"
did = "+14155550198"

[console]
session_secret = "{secrets.token_hex(32)}"
secure_cookie = false
allow_registration = false
''')
        self.path.chmod(0o600)

    def start(self, create_admin=False, phone_grants=None):
        self.cj = http.cookiejar.CookieJar()
        self.web = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(self.cj))
        args = [str(BINARY), "--conf", str(self.path)]
        if create_admin:
            provision = run_process(args + ["--super-username", "local-admin", "--super-password", self.password],
                                    REPO, self.log)
            assert provision.wait(timeout=15) == 0, "Creating the local console user failed"
        self.process = run_process(
            args, REPO, self.log,
            {"RAYAHQ_PHONE_VOICEMAIL_GRANTS": (
                json.dumps(phone_grants) if phone_grants is not None else None
            )},
        )

        def available():
            if self.process.poll() is not None:
                raise AssertionError("Local PBX exited during startup")
            try:
                with urllib.request.urlopen(self.base + "/console/login", timeout=0.5):
                    return True
            except (OSError, urllib.error.URLError):
                return False

        wait_until(available, timeout=20, label="local PBX console")
        self.http("/console/login", "POST", urllib.parse.urlencode({
            "identifier": "local-admin", "password": self.password,
        }).encode())
        html = self.http("/console/pilot-voicemail")
        assert b"<title>Pilot Voicemail" in html and b'href="/console/routing"' in html, (
            "logged in admin must see the inbox and the RustPBX sidebar"
        )

    def http(self, path, method="GET", data=None, expected=200, csrf=True, anonymous=False, timeout=5,
             extra_headers=None):
        if isinstance(data, dict):
            data = json.dumps(data).encode()
            headers = {"Content-Type": "application/json"}
        else:
            headers = {"Content-Type": "audio/wav" if path.endswith("/greeting") else "application/x-www-form-urlencoded"} if data else {}
        token = next((cookie.value for cookie in self.cj if cookie.name == "csrf_token"), None)
        if csrf and token:
            headers["X-CSRF-Token"] = token
        headers.update(extra_headers or {})
        req = urllib.request.Request(self.base + path, data=data, headers=headers, method=method)
        if anonymous:
            opener = urllib.request.build_opener()
        else:
            opener = self.web
        try:
            response = opener.open(req, timeout=timeout)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            assert response.status == expected, f"{method} {path}: wanted {expected}, got {response.status}"
            return response.read()

    def inbox(self):
        payload = json.loads(self.http("/api/pilot-voicemail"))
        return {box["key"]: box for box in payload["mailboxes"]}

    def configure(self, key, enabled, rings):
        self.http(f"/api/pilot-voicemail/{key}/settings", "PUT", {"enabled": enabled, "rings": rings}, 204)

    def close(self):
        for phone in reversed(self.phones):
            phone.close()
        if self.process is not None:
            stop(self.process)

    def deposit(self, caller, number, mailbox, ringing=(), min_delay=0, max_delay=5, reject=None,
                finish_by_dtmf=False, greeting_tone=None):
        initial = self.inbox()
        offset = len(caller.events())
        offsets = {phone: len(phone.events()) for phone in ringing}
        started = time.monotonic()
        caller.dial(number)
        for phone in ringing:
            wait_until(lambda: "Incoming call from:" in phone.events(offsets[phone]),
                       timeout=4, label=f"{phone.name} ringing")
        if reject:
            reject.command("hangup")  # Sends SIP 486 for an unanswered incoming call.
        wait_until(lambda: "Call established" in caller.events(offset), timeout=max_delay,
                   label=f"{mailbox} voicemail answers")
        elapsed = time.monotonic() - started
        assert min_delay <= elapsed <= max_delay, (mailbox, elapsed)
        if ringing:
            for phone in ringing:
                wait_until(lambda: re.search("session closed|terminated|terminate call|rejecting incoming call",
                                             phone.events(offsets[phone]), re.I),
                           label=f"{phone.name} stops ringing on fallback")
        wait_until(lambda: "SRTP is Enabled" in caller.events(offset), label="secure media")
        time.sleep(8)
        if finish_by_dtmf:
            caller.command("sndcode", "#")
            wait_until(lambda: "session closed" in caller.events(offset), label="# ends voicemail")
        else:
            caller.command("hangup")
        message_id = wait_until(lambda: self.message_after(mailbox, initial), label=f"{mailbox} recording")
        assert all(len(box["messages"]) == len(initial[key]["messages"])
                   for key, box in self.inbox().items() if key != mailbox)
        audio = self.http(f"/api/pilot-voicemail/{mailbox}/messages/{message_id}")
        with wave.open(io.BytesIO(audio), "rb") as sound:
            assert sound.getnchannels() == 1 and sound.getsampwidth() == 2
            rate = sound.getframerate()
            samples = array.array("h", sound.readframes(sound.getnframes()))
        assert len(samples) >= rate, f"{mailbox}: less than a second of recorded audio"
        segment = samples[rate // 2:rate + rate // 2]
        assert tone_energy(segment, rate, 620) > max(tone_energy(segment, rate, 880) * 5, 1e9), (
            f"{mailbox}: the caller's tone was not captured"
        )
        assert_received_tones(caller, (1000, greeting_tone) if greeting_tone else (1000,))
        print(f"{mailbox}: recorded caller audio after {elapsed:.1f}s in the right inbox", flush=True)
        return message_id

    def message_after(self, key, initial):
        new = self.inbox()[key]["messages"]
        return new[0]["id"] if len(new) == len(initial[key]["messages"]) + 1 else None


def assert_received_tones(caller, tones, absent=()):
    def closed_capture():
        # The client logs call closure before its audio thread finalizes the WAV.
        data = caller.rx.read_bytes()
        if len(data) > 44 and int.from_bytes(data[4:8], "little") + 8 == len(data):
            return data
        return None

    capture = wait_until(closed_capture, timeout=4, label="caller audio finalization")
    with wave.open(io.BytesIO(capture), "rb") as sound:
        rate = sound.getframerate()
        samples = array.array("h", sound.readframes(sound.getnframes()))
    width = rate // 10
    def first_heard(tone):
        for index in range(0, len(samples) - width, width // 2):
            block = samples[index:index + width]
            if tone_energy(block, rate, tone) > max(0.4 * width * sum(v * v for v in block), 1e10):
                return index / rate
        return None

    positions = []
    for tone in tones:
        at = first_heard(tone)
        assert at is not None, f"Caller did not receive the {tone} Hz tone"
        positions.append(at)
    for tone in absent:
        assert first_heard(tone) is None, f"Caller unexpectedly received the {tone} Hz tone"
    return positions


def greeting_fixture(tone):
    output = io.BytesIO()
    with wave.open(output, "wb") as sound:
        sound.setparams((1, 2, RATE, 0, "NONE", "not compressed"))
        samples = array.array("h", (round(5000 * math.sin(2 * math.pi * tone * i / RATE)) for i in range(RATE)))
        sound.writeframes(samples.tobytes())
    return output.getvalue()


def narrowband_speech(text, lead_silence=1.75):
    """Return 8 kHz mono PCM speech, deliberately delayed past the greeting.

    This is intentionally local-only: macOS `say` makes the normal developer
    path deterministic enough for the SIP harness, while espeak is a useful
    fallback on non-macOS development machines. ffmpeg owns the resampling and
    silence concatenation so Baresip receives the exact wire-friendly format.
    """
    assert 1.5 <= lead_silence <= 2, "speech must leave 1.5-2 seconds for the greeting"
    assert shutil.which("ffmpeg"), "Real Parakeet mode requires ffmpeg"
    with tempfile.TemporaryDirectory(prefix="pilot-voicemail-speech-") as temp:
        temp = Path(temp)
        source = temp / "speech.aiff"
        if shutil.which("say"):
            subprocess.run(["say", "-o", str(source), text], check=True, capture_output=True)
        elif shutil.which("espeak"):
            source = temp / "speech.wav"
            subprocess.run(["espeak", "-w", str(source), text], check=True, capture_output=True)
        else:
            raise AssertionError("Real Parakeet mode requires macOS say or espeak")
        output = temp / "caller.wav"
        subprocess.run([
            "ffmpeg", "-y", "-f", "lavfi", "-t", str(lead_silence), "-i", "anullsrc=r=8000:cl=mono",
            "-i", str(source), "-filter_complex", "[0:a][1:a]concat=n=2:v=0:a=1", "-ar", str(RATE),
            "-ac", "1", "-c:a", "pcm_s16le", str(output),
        ], check=True, capture_output=True)
        return output.read_bytes()


def silence_calls(lab):
    lab.http("/api/pilot-voicemail/9902/greeting", "PUT", greeting_fixture(540), 204)
    for pattern, earliest, latest, save in [
        ("." * 24, 9, 12, False),
        ("TTTT..T" + "." * 17, 11, 14, True),
    ]:
        before = lab.inbox()
        phone = Phone(lab, "9910", lab.password, pattern=pattern)
        offset = len(phone.events())
        phone.dial("9902")
        wait_until(lambda: "Call established" in phone.events(offset), label="voicemail answer")
        start = time.monotonic()
        wait_until(lambda: "session closed" in phone.events(offset), timeout=latest, label="silence hangup")
        duration = time.monotonic() - start
        assert earliest <= duration <= latest, duration
        assert_received_tones(phone, (1000, 540))
        phone.close()
        if save:
            message = wait_until(lambda: lab.message_after("9902", before), label="saved voicemail")
            audio = lab.http(f"/api/pilot-voicemail/9902/messages/{message}")
            with wave.open(io.BytesIO(audio), "rb") as wav:
                samples = array.array("h", wav.readframes(wav.getnframes()))
                rate = wav.getframerate()
            assert tone_energy(samples[4 * rate:5 * rate], rate, 620) > 1e9
        else:
            assert not lab.inbox()["9902"]["messages"]
        print(f"Silence hangup at {duration:.1f}s, saved={save}", flush=True)


def exercise(lab):
    configure = runpy.run_path(str(REPO / "crates/pilot-voicemail/deploy/configure.py"))
    text = lab.path.read_text().replace(
        "[proxy.locator]",
        '[[proxy.user_backends]]\ntype = "extension"\nttl = 0\n\n[proxy.locator]',
    )
    text += f'\n[recording]\npath = "{lab.root}/recordings"\nsamplerate = 8000\n'
    text = configure["configured_text"](text)
    assert configure["configured_text"](text) == text
    lab.path.write_text(text)
    lab.start(create_admin=True)
    assert set(lab.inbox()) == {"9901", "9902", "group"}
    lab.http("/api/pilot-voicemail", expected=401, anonymous=True)
    lab.http("/api/pilot-voicemail/9901/settings", "PUT", {"enabled": True, "rings": 1}, 403, csrf=False)
    lab.http("/api/pilot-voicemail/9901/settings", "PUT", {"enabled": True, "rings": 0}, 422)
    for mailbox in ("9901", "9902", "group"):
        lab.configure(mailbox, True, 1)

    if os.getenv("VOICEMAIL_TEST_SILENCE"):
        return silence_calls(lab)

    caller = Phone(lab, "9910", lab.password)
    first = Phone(lab, "9901", lab.password)
    second = Phone(lab, "9902", lab.password)
    external = Phone(lab, "4155550199", None, local_port=lab.carrier_port)

    own = lab.deposit(external, "14155550197", "9901", ringing=(first,), min_delay=5.5, max_delay=10)
    received = lab.inbox()["9901"]["messages"][0]
    assert received["caller"] == "4155550199", received
    assert received["duration_seconds"] > 1, received
    time.sleep(1)

    offsets = [len(p.events()) for p in (caller, first, second)]
    caller.dial("9899")
    for index, phone in enumerate((first, second), 1):
        wait_until(lambda: "Incoming call from:" in phone.events(offsets[index]), label=f"parallel {phone.name} ringing")
    second.command("accept")
    wait_until(lambda: "Call established" in caller.events(offsets[0]), label="group answer")
    wait_until(lambda: re.search("session closed|terminated|terminate call", first.events(offsets[1]), re.I), label="other group member cancelled")
    caller.command("hangup")
    for index, phone in ((0, caller), (2, second)):
        wait_until(lambda: re.search("session closed|terminated|terminate call", phone.events(offsets[index]), re.I),
                   label=f"{phone.name} finished the answered call")
    time.sleep(1)
    assert len(lab.inbox()["9901"]["messages"]) == 1
    assert not lab.inbox()["group"]["messages"]
    print("Answered group call rings both members, cancels the other leg, and leaves no message", flush=True)

    lab.deposit(caller, "9901", "9901", ringing=(first,), max_delay=3, reject=first)

    # 9902 has never been removed from the test. Closing it cleanly sends a
    # deregistration. The PBX should route immediately after explicit logout.
    second.close()
    time.sleep(.55)
    offline = lab.deposit(caller, "9902", "9902")
    lab.configure("group", True, 2)
    shared = lab.deposit(external, "14155550198", "group", ringing=(first,), min_delay=11.5, max_delay=16)

    lab.configure("9902", False, 2)
    before = len(caller.events())
    caller.dial("9902")
    wait_until(lambda: re.search("session closed|terminated|terminate call", caller.events(before), re.I), label="disabled offline call rejected")
    assert "Call established" not in caller.events(before)
    assert len(lab.inbox()["9902"]["messages"]) == 1
    lab.configure("group", False, 1)
    before_caller = len(caller.events())
    before_target = len(first.events())
    caller.dial("9899")
    wait_until(lambda: "Incoming call from:" in first.events(before_target), label="disabled group still rings")
    wait_until(lambda: re.search("session closed|terminated|terminate call", caller.events(before_caller), re.I), timeout=13,
               label="disabled group stops ringing without voicemail")
    assert "Call established" not in caller.events(before_caller)
    assert len(lab.inbox()["group"]["messages"]) == 1
    print("Disabled mailboxes skip voicemail, and the disabled group still rings", flush=True)

    first.close()
    greetings = {key: f"/api/pilot-voicemail/{key}/greeting" for key in ("9901", "9902", "group")}
    assert lab.http(greetings["9901"], expected=401, anonymous=True)
    lab.http(greetings["9901"], "PUT", greeting_fixture(430), 403, csrf=False)
    lab.http(greetings["9901"], "PUT", b"invalid WAV", 422)
    default_greeting = lab.http(greetings["group"])
    lab.http(greetings["9901"], "PUT", greeting_fixture(430), 204)
    lab.http(greetings["9902"], "PUT", greeting_fixture(540), 204)
    assert lab.http(greetings["9901"] + "?default=true") == default_greeting
    assert lab.http(greetings["9901"]) != lab.http(greetings["9902"])
    assert lab.http(greetings["group"]) == default_greeting
    lab.deposit(external, "14155550197", "9901", max_delay=3, greeting_tone=430)
    print("Carrier DID follows the PBX route to the offline extension and plays its custom greeting", flush=True)
    lab.configure("group", True, 1)
    lab.deposit(external, "14155550198", "group", max_delay=3, finish_by_dtmf=True)
    lab.configure("group", False, 1)

    lab.close()
    legacy_id = str(uuid.uuid4())
    (lab.root / "mail" / "9901" / f"{legacy_id}.wav").write_bytes(greeting_fixture(430))
    lab.start()
    contents = lab.inbox()
    legacy = next(message for message in contents["9901"]["messages"] if message["id"] == legacy_id)
    assert legacy["caller"] is None and legacy["duration_seconds"] == 1, legacy
    assert contents["9901"]["custom_greeting"] and contents["9902"]["custom_greeting"]
    assert not contents["group"]["custom_greeting"]
    lab.http(greetings["9901"], "DELETE", expected=204)
    assert lab.http(greetings["9901"]) == default_greeting
    assert lab.inbox()["9902"]["custom_greeting"]
    assert contents["9902"]["settings"] == {"enabled": False, "rings": 2}
    assert contents["group"]["settings"] == {"enabled": False, "rings": 1}
    for key, expected_id in (("9901", own), ("9902", offline), ("group", shared)):
        assert any(message["id"] == expected_id for message in contents[key]["messages"])
    lab.http(f"/api/pilot-voicemail/9901/messages/{own}", "DELETE", expected=204)
    assert not (lab.root / "mail" / "9901" / f"{own}.json").exists()
    assert all(message["id"] != own for message in lab.inbox()["9901"]["messages"])
    default_path = "/api/pilot-voicemail/default/greeting"
    assert lab.http(default_path, expected=401, anonymous=True)
    lab.http(default_path, "PUT", greeting_fixture(490), 403, csrf=False)
    lab.http(default_path, "PUT", b"invalid WAV", 422)
    custom_two = lab.http(greetings["9902"])
    lab.http(default_path, "PUT", greeting_fixture(490), 204)
    replacement = lab.http(default_path)
    assert replacement != default_greeting
    assert lab.http(greetings["9901"]) == replacement
    assert lab.http(greetings["9902"]) == custom_two
    lab.close()
    lab.start()
    assert lab.http(default_path) == replacement
    external = Phone(lab, "4155550199", None, local_port=lab.carrier_port)
    lab.deposit(external, "14155550197", "9901", max_delay=3, greeting_tone=490)

    # Create an extension through the normal console API after startup.
    lab.http("/api/extensions", "PUT", {"extension": "9911", "voicemail_disabled": False})
    new_caller = Phone(lab, "9910", lab.password)
    offset = len(new_caller.events())
    new_caller.dial("9911")
    wait_until(lambda: "Call established" in new_caller.events(offset), label="new extension voicemail answers")
    time.sleep(3)
    new_caller.command("sndcode", "#")
    wait_until(lambda: "session closed" in new_caller.events(offset), label="new extension voicemail disconnects")
    assert_received_tones(new_caller, (490, 1000))
    print("A newly created extension played the saved PBX-wide greeting and beep.", flush=True)
    print("Settings and recordings survived restart. Auth, CSRF, playback and deletion verified.", flush=True)
    # Fresh caller, immediate answer, 1s tone with no leading silence of its own.
    # Ensure a receiver opening 300ms late still gets the beginning.
    with wave.open(str(external.rx), "rb") as playback:
        rate = playback.getframerate()
        audio = array.array("h", playback.readframes(playback.getnframes()))
    width = rate // 50
    speech = [i for i in range(0, len(audio) - width, width)
              if tone_energy(audio[i:i + width], rate, 490) > 1e10]
    assert speech and 0.35 <= speech[0] / rate <= 1.2, "Incorrect greeting lead-in"
    assert len(speech) >= 45, "Lost over 100 ms of the opening tone"
    print(f"First greeting tone at {speech[0] / rate:.2f}s, {len(speech) * 20}ms received.", flush=True)


def main():
    assert BINARY.is_file(), "Build the add-on first"
    assert shutil.which("baresip"), "Baresip is required for the SIP test"
    scratch = tempfile.mkdtemp(prefix="pilot-voicemail-local-")
    lab = Lab(Path(scratch))
    try:
        exercise(lab)
    except BaseException:
        print(f"Test logs and synthetic recordings are in {scratch}", flush=True)
        raise
    finally:
        lab.close()
    shutil.rmtree(scratch)


if __name__ == "__main__":
    main()
