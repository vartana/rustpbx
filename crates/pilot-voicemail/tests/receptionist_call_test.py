#!/usr/bin/env python3
"""Isolated Baresip/SRTP calls through the PBX with real or simulated local speech services."""

import array
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import re
import secrets
import tempfile
import threading
import urllib.error
import urllib.parse
import urllib.request
import wave

from local_call_test import Lab, Phone, assert_received_tones, greeting_fixture, narrowband_speech, tone_energy, wait_until


UTTERANCES = {
    460: "connect me to extension 9901",
    520: "I need help with an invoice",
    620: "what is your address",
    680: "what are your business hours",
    745: "transfer to sip:billing@example.org",
    805: "connect me to extension 9902",
}

RESPONSES = {
    "Hello, how may I direct your call?": 1190,
    "I can connect you to our operator.": 1320,
    "123 Main Street": 1535,
    "Every day, 12:00 AM to 11:59 PM.": 1700,
    "What else can I help with?": 1800,
    "Thanks for calling. Goodbye.": 1900,
    "Any other questions?": 1810,
    "Thanks for testing. Goodbye.": 1910,
}


class Speech(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, status, body, content_type="application/json"):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def authorized(self):
        if self.headers.get("Authorization") == "Bearer " + self.server.token:
            return True
        self.reply(401, b"{}")
        return False

    def do_GET(self):
        if self.authorized():
            assert self.path == "/voices"
            self.reply(200, b'[{"id":"test-voice","name":"Lab Voice"}]')

    def do_POST(self):
        data = self.rfile.read(int(self.headers["Content-Length"]))
        if not self.authorized():
            return
        if self.path == "/synthesize":
            request = json.loads(data)
            assert request["voice_id"] == "test-voice"
            self.reply(200, greeting_fixture(RESPONSES[request["text"]]), "audio/wav")
            return
        assert self.path == "/transcribe"
        if self.server.fail:
            self.reply(503, b"{}")
            return
        if self.server.parakeet_url:
            request = urllib.request.Request(
                self.server.parakeet_url, data=data,
                headers={"Content-Type": "audio/wav", **self.server.parakeet_headers}, method="POST",
            )
            try:
                with urllib.request.urlopen(request, timeout=self.server.parakeet_timeout) as response:
                    self.reply(response.status, response.read(), response.headers.get_content_type())
            except urllib.error.HTTPError as error:
                self.reply(error.code, error.read(), error.headers.get_content_type())
            except urllib.error.URLError:
                self.reply(503, b"{}")
            return
        with wave.open(io.BytesIO(data), "rb") as wav:
            assert wav.getnchannels() == 1 and wav.getsampwidth() == 2
            rate = wav.getframerate()
            samples = array.array("h", wav.readframes(wav.getnframes()))
        usable = samples[rate // 10:rate // 2]
        energies = {tone: tone_energy(usable, rate, tone) for tone in UTTERANCES}
        tone = max(energies, key=energies.get)
        assert energies[tone] > 1e9, "transcription request did not contain caller audio"
        self.reply(200, json.dumps({"text": UTTERANCES[tone]}).encode())


def configure(lab, speech_endpoint):
    text = lab.path.read_text().replace('addons = ["pilot_voicemail"]', 'addons = ["pilot_voicemail", "ai_receptionist"]')
    text = text.replace("[[proxy.routes]]", '''
[[proxy.routes]]
name = "synthetic receptionist"
app = "ai_receptionist"
auto_answer = false

[proxy.routes.match]
"to.user" = "^9888$"

[[proxy.routes]]''', 1)
    text += f'''

[proxy.queues.billing]
name = "billing"
accept_immediately = true
strategy = {{ mode = "parallel", targets = [{{ uri = "sip:9902@localhost" }}] }}

[addons.ai_receptionist]
storage_dir = "{lab.root}/receptionist"
speech_endpoint = "{speech_endpoint}"
'''
    lab.path.write_text(text)


def profile(voice_id="test-voice"):
    return {
        "enabled": True,
        "greeting": "Hello, how may I direct your call?",
        "voice_id": voice_id,
        "destinations": [
            {"id": "alex", "label": "Alex", "target": {"extension": "9901"}},
            {"id": "jo", "label": "Jo", "target": {"extension": "9902"}},
            {"id": "billing", "label": "Billing", "notes": "invoice balances", "target": {"queue": "billing"}},
        ],
        "fallback_id": "alex",
        "fallback_message": "I can connect you to our operator.",
        "address": "123 Main Street",
        "hours": {
            "timezone": "America/Phoenix",
            "business": "\n".join(f"{day} 00:00-23:59" for day in ("Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun")),
        },
    }


def transfer(lab, tone, recipient, fallback=False, speech=None, real_tts=False):
    caller = Phone(lab, "9910", lab.password, pattern="TTTSS", tone_hz=tone, audio_wav=speech)
    offset = len(recipient.events())
    try:
        caller.dial("9888")
        wait_until(lambda: "Incoming call from:" in recipient.events(offset), timeout=12, label="approved recipient rings")
        recipient.command("accept")
        wait_until(lambda: "Call established" in recipient.events(offset), label="approved leg answers")
        caller.command("hangup")
        if real_tts:
            assert_audible_capture(caller)
        else:
            expected = (1190, 1320) if fallback else (1190,)
            assert_received_tones(caller, expected)
    finally:
        caller.close()


def facts(lab, tone, answer_tone, follow_up_tone=1800, goodbye_tone=1900, silence_seconds=6):
    caller = Phone(lab, "9910", lab.password, pattern="TTTSSSSSSSS", tone_hz=tone)
    try:
        caller.dial("9888")
        wait_until(
            lambda: "session closed" in caller.events(),
            timeout=12 + silence_seconds,
            label="fact reply, follow-up and goodbye",
        )
        greeting, answer, follow_up, goodbye = assert_received_tones(
            caller, (1190, answer_tone, follow_up_tone, goodbye_tone), absent=(1320,)
        )
        assert greeting < answer < follow_up < goodbye, "caller prompts played out of order"
        assert silence_seconds + 0.65 <= goodbye - follow_up <= silence_seconds + 1.75, (
            f"unexpected wait through the one-second follow-up and silence: {goodbye - follow_up:.2f}s"
        )
    finally:
        caller.close()


def assert_audible_capture(caller):
    """Check that the real TTS greeting reached the caller without assuming its waveform."""
    def closed_capture():
        data = caller.rx.read_bytes()
        return data if len(data) > 44 and int.from_bytes(data[4:8], "little") + 8 == len(data) else None

    capture = wait_until(closed_capture, timeout=4, label="caller audio finalization")
    with wave.open(io.BytesIO(capture), "rb") as sound:
        samples = array.array("h", sound.readframes(sound.getnframes()))
    assert samples and max(abs(sample) for sample in samples) > 300, "caller did not capture audible real TTS"


def real_http_settings():
    endpoint = os.getenv("RECEPTIONIST_REAL_HTTP_URL")
    token = os.getenv("RECEPTIONIST_REAL_HTTP_TOKEN")
    if not endpoint:
        assert not token, "RECEPTIONIST_REAL_HTTP_TOKEN requires RECEPTIONIST_REAL_HTTP_URL"
        return None
    parsed = urllib.parse.urlsplit(endpoint)
    private_host = parsed.hostname in {"127.0.0.1", "::1", "localhost"} or re.fullmatch(
        r"srv-captain--[a-z0-9-]+", parsed.hostname or ""
    )
    assert parsed.scheme == "http" and private_host, (
        "RECEPTIONIST_REAL_HTTP_URL must use loopback or a private CapRover service hostname"
    )
    assert not parsed.username and not parsed.password and parsed.path in {"", "/"} and not parsed.query and not parsed.fragment, (
        "RECEPTIONIST_REAL_HTTP_URL must be a URL base without credentials, path, query, or fragment"
    )
    assert token, "RECEPTIONIST_REAL_HTTP_TOKEN is required with RECEPTIONIST_REAL_HTTP_URL"
    return endpoint.rstrip("/"), token


def main():
    real = real_http_settings()
    parakeet_url = os.getenv("PARAKEET_HTTP_URL")
    assert not (real and parakeet_url), "Real PocketTTS mode and Parakeet proxy mode are separate test modes"
    service = None
    if not real:
        service = ThreadingHTTPServer(("127.0.0.1", 0), Speech)
        service.token = secrets.token_hex(32)
        service.fail = False
        service.parakeet_url = parakeet_url
    if parakeet_url:
        endpoint = urllib.parse.urlsplit(service.parakeet_url)
        assert endpoint.scheme == "http" and endpoint.hostname == "127.0.0.1" and endpoint.path == "/transcribe", (
            "Real Parakeet mode requires the local loopback /transcribe endpoint"
        )
    if service:
        service.parakeet_timeout = float(os.getenv("PARAKEET_HTTP_TIMEOUT", "15"))
    authorization = os.getenv("PARAKEET_HTTP_AUTH")
    token = os.getenv("PARAKEET_HTTP_TOKEN")
    assert not (authorization and token), "Set only PARAKEET_HTTP_AUTH or PARAKEET_HTTP_TOKEN"
    if service:
        service.parakeet_headers = {"Authorization": authorization or f"Bearer {token}"} if (authorization or token) else {}
    previous_token = os.environ.get("AI_RECEPTIONIST_SPEECH_TOKEN")
    os.environ["AI_RECEPTIONIST_SPEECH_TOKEN"] = real[1] if real else service.token
    with tempfile.TemporaryDirectory(prefix="rustpbx-receptionist-") as temp:
        lab = Lab(Path(temp))
        if service:
            threading.Thread(target=service.serve_forever, daemon=True).start()
        try:
            configure(lab, real[0] if real else f"http://127.0.0.1:{service.server_port}")
            lab.start(create_admin=True)
            for ext in ("9901", "9902"):
                lab.http("/api/extensions", "PUT", {"extension": ext, "display_name": ext})
            path = "/api/ai-receptionist"
            assert b"AI Receptionist" in lab.http("/console/ai-receptionist")
            assert json.loads(lab.http(path))["profile"]["enabled"] is False
            voice_id = "__pockettts_default__" if real else "test-voice"
            state = json.loads(lab.http(path))
            if real:
                assert any(voice["id"] == voice_id for voice in state["voices"]), (
                    "real adapter voices picker did not offer __pockettts_default__"
                )
            greeting = profile(voice_id)["greeting"]
            assert lab.http(path + "/preview", "POST", {"voice_id": voice_id, "text": greeting})[:4] == b"RIFF"
            settings = profile(voice_id)
            if real:
                # A failed recognition must not ring 9901 by way of the fallback.
                settings["fallback_id"] = ""
            lab.http(path, "PUT", settings, 204, timeout=40 if real else 5)
            alex = Phone(lab, "9901", lab.password)
            if real:
                transfer(lab, 460, alex, speech=narrowband_speech(UTTERANCES[460]), real_tts=True)
                jo = Phone(lab, "9902", lab.password)
                transfer(lab, 520, jo, speech=narrowband_speech(UTTERANCES[520]), real_tts=True)
                jo.close()
                alex.close()
                print("Real PocketTTS + Parakeet calls passed: exact preview RIFF, extension 9901 and billing queue to 9902 rang and answered", flush=True)
                return
            if service.parakeet_url:
                # The loopback service still supplies deterministic TTS; only
                # /transcribe is proxied to the caller's local Parakeet HTTP endpoint.
                transfer(lab, 460, alex, speech=narrowband_speech(UTTERANCES[460]))
                jo = Phone(lab, "9902", lab.password)
                transfer(lab, 520, jo, speech=narrowband_speech(UTTERANCES[520]))
                jo.close()
                print("Real Parakeet HTTP calls passed: extension 9901 and billing queue to 9902", flush=True)
                alex.close()
                return
            else:
                transfer(lab, 460, alex)
            transfer(lab, 805, alex, fallback=True)
            transfer(lab, 745, alex, fallback=True)
            service.fail = True
            transfer(lab, 460, alex, fallback=True)
            service.fail = False
            if not service.parakeet_url:
                jo = Phone(lab, "9902", lab.password)
                transfer(lab, 520, jo)
                jo.close()
            alex.close()
            facts(lab, 620, 1535)
            facts(lab, 680, 1700)
            settings["conversation"] = {
                "follow_up": "Any other questions?",
                "silence_seconds": 3,
                "goodbye": "Thanks for testing. Goodbye.",
            }
            lab.http(path, "PUT", settings, 204)
            assert json.loads(lab.http(path))["profile"]["conversation"] == settings["conversation"]
            facts(lab, 620, 1535, follow_up_tone=1810, goodbye_tone=1910, silence_seconds=3)
            print("Synthetic receptionist calls passed: preview, extension, queue, offline and service fallback, address and hours")
        except Exception:
            print(lab.log.read_text(errors="replace")[-12000:])
            raise
        finally:
            lab.close()
            if service:
                service.shutdown()
                service.server_close()
            if previous_token is None:
                os.environ.pop("AI_RECEPTIONIST_SPEECH_TOKEN", None)
            else:
                os.environ["AI_RECEPTIONIST_SPEECH_TOKEN"] = previous_token


if __name__ == "__main__":
    main()
