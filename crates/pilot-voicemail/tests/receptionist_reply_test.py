#!/usr/bin/env python3
"""Measure real fact replies over synthetic PCMU SIP, using only test audio."""

import array
import io
import json
import math
import os
import re
from pathlib import Path
import statistics
import tempfile
import urllib.request
import wave

from local_call_test import Lab, Phone, narrowband_speech, wait_until
from receptionist_call_test import configure, profile, real_http_settings


def pcm(payload):
    with wave.open(io.BytesIO(payload), "rb") as audio:
        assert audio.getnchannels() == 1 and audio.getsampwidth() == 2
        return audio.getframerate(), array.array("h", audio.readframes(audio.getnframes()))


def sounding_spans(rate, samples):
    spans = []
    width = rate // 50
    for index in range(0, len(samples) - width, width):
        if sum(sample * sample for sample in samples[index:index + width]) <= 130**2 * width:
            continue
        start, end = index / rate, (index + width) / rate
        if spans and start - spans[-1][1] <= 0.35:
            spans[-1][1] = end
        else:
            spans.append([start, end])
    return [span for span in spans if span[1] - span[0] >= 0.12]


def captured_call(lab, question):
    caller = Phone(lab, "9910", lab.password, audio_wav=narrowband_speech(question))
    try:
        caller.dial("9888")
        wait_until(lambda: "session closed" in caller.events(), timeout=24, label="fact reply and fallback")

        def finalized():
            data = caller.rx.read_bytes()
            return data if len(data) > 44 and int.from_bytes(data[4:8], "little") + 8 == len(data) else None

        return pcm(caller.tx.read_bytes()), pcm(wait_until(finalized, timeout=4, label="final caller WAV"))
    finally:
        caller.close()


def check_spoken_reply(endpoint, token, expected, rate, samples):
    payload = io.BytesIO()
    with wave.open(payload, "wb") as audio:
        audio.setparams((1, 2, rate, 0, "NONE", "not compressed"))
        audio.writeframes(samples.tobytes())
    request = urllib.request.Request(
        endpoint + "/transcribe",
        data=payload.getvalue(),
        headers={"Authorization": "Bearer " + token, "Content-Type": "audio/wav"},
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        transcript = json.load(response)["text"].lower()
    normalized = re.sub(r"[^a-z0-9]", "", transcript)
    for alternatives in expected:
        assert any(fragment in normalized for fragment in alternatives), f"Spoken reply did not contain {alternatives}"


def main():
    endpoint, token = real_http_settings()
    os.environ["AI_RECEPTIONIST_SPEECH_TOKEN"] = token
    repeat = int(os.getenv("RECEPTIONIST_FACT_REPEATS", "3"))
    latencies = []
    with tempfile.TemporaryDirectory(prefix="rustpbx-receptionist-replies-") as temp:
        lab = Lab(Path(temp))
        try:
            configure(lab, endpoint)
            lab.start(create_admin=True)
            for extension in ("9901", "9902"):
                lab.http("/api/extensions", "PUT", {"extension": extension, "display_name": extension})
            settings = profile("__pockettts_default__")
            settings.update(
                greeting="How can I help?",
                fallback_id="",
                fallback_message="Goodbye.",
                address="Our office is at 123 Main Street in Phoenix, Arizona.",
            )
            lab.http("/api/ai-receptionist", "PUT", settings, 204)
            for _ in range(repeat):
                for question, expected in (
                    ("Please tell me your office address", (("mainstreet",), ("phoenix",))),
                    ("What time do you open?", (("everyday",), ("1159", "elevenfiftynine"))),
                ):
                    sent, (rate, samples) = captured_call(lab, question)
                    end_of_speech = sounding_spans(*sent)[-1][1]
                    received = sounding_spans(rate, samples)
                    assert len(received) == 3, "Expected a greeting, a spoken reply, and the goodbye"
                    start, end = received[1]
                    low = int(max(0, start - 0.15) * rate)
                    high = int((end + 0.15) * rate)
                    check_spoken_reply(endpoint, token, expected, rate, samples[low:high])
                    assert start > end_of_speech
                    latencies.append(round(1000 * (start - end_of_speech)))
        finally:
            lab.close()
    p95 = sorted(latencies)[math.ceil(len(latencies) * 0.95) - 1]
    result = {"n": len(latencies), "median_ms": statistics.median(latencies), "p95_ms": p95, "samples_ms": latencies}
    print("RECEPTIONIST_REPLY_LATENCY " + json.dumps(result), flush=True)


if __name__ == "__main__":
    main()
