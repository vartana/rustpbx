import io
import os
import wave

import httpx
import pytest
from fastapi.testclient import TestClient

os.environ.update({"RECEPTIONIST_BEARER_TOKEN": "x" * 32, "VOICESTUDIO_API_KEY": "voice-key"})
from app.main import app  # noqa: E402
from app.asr import Parakeet  # noqa: E402


def wav_bytes(seconds=1):
    output = io.BytesIO()
    with wave.open(output, "wb") as wav:
        wav.setnchannels(1); wav.setsampwidth(2); wav.setframerate(8000); wav.writeframes(b"\0\0" * 8000 * seconds)
    return output.getvalue()


@pytest.fixture
def client(monkeypatch):
    monkeypatch.setattr(Parakeet, "warmup", lambda self: setattr(self, "model", object()))
    with TestClient(app) as client:
        def upstream(request):
            assert request.headers["authorization"] == "Bearer voice-key"
            if request.url.path == "/profiles":
                return httpx.Response(200, json=[{"id": "clinic_voice", "name": "Clinic Voice", "ref_text": "ignored"}])
            if request.url.path == "/history/test-render":
                assert request.method == "DELETE"
                return httpx.Response(200, json={"deleted": True})
            assert request.url.path == "/generate"
            assert request.headers["content-type"].startswith("application/x-www-form-urlencoded")
            assert b"profile_id=clinic_voice" in request.content and b"text=Hello" in request.content
            return httpx.Response(200, content=wav_bytes(), headers={
                "content-type": "audio/wav", "x-audio-id": "test-render",
            })
        client.app.state.client = httpx.AsyncClient(transport=httpx.MockTransport(upstream), headers={"Authorization": "Bearer voice-key"})
        yield client


AUTH = {"Authorization": "Bearer " + "x" * 32}


def test_voices_adapts_real_voicestudio_profiles(client):
    assert client.get("/voices", headers=AUTH).json() == [{"id": "clinic_voice", "name": "Clinic Voice"}]


def test_pockettts_builtin_and_saved_voices_share_the_picker(client):
    from dataclasses import replace

    client.app.state.settings = replace(client.app.state.settings, voice_engine="pockettts")

    def upstream(request):
        if request.url.path == "/profiles":
            return httpx.Response(200, json=[{"id": "clinic_voice", "name": "Clinic Voice"}])
        assert request.url.path == "/generate"
        assert b"engine=pockettts" in request.content
        assert b"profile_id=" not in request.content
        return httpx.Response(200, content=wav_bytes())

    client.app.state.client = httpx.AsyncClient(transport=httpx.MockTransport(upstream))
    voices = client.get("/voices", headers=AUTH).json()
    assert [voice["id"] for voice in voices] == ["__pockettts_default__", "clinic_voice"]
    result = client.post("/synthesize", headers=AUTH, json={"voice_id": voices[0]["id"], "text": "Hello"})
    assert result.status_code == 200 and result.content.startswith(b"RIFF")


def test_synthesize_uses_real_generate_form_contract(client):
    response = client.post("/synthesize", headers=AUTH, json={"voice_id": "clinic_voice", "text": "Hello"})
    assert response.status_code == 200 and response.headers["content-type"] == "audio/wav" and response.content.startswith(b"RIFF")


def test_transcribe_rejects_oversize_or_wrong_media_without_model(client):
    assert client.post("/transcribe", headers={**AUTH, "Content-Type": "audio/mpeg"}, content=b"no").status_code == 415
    assert client.post("/transcribe", headers={**AUTH, "Content-Type": "audio/wav"}, content=wav_bytes(13)).status_code == 413


def test_transcribe_accepts_pbx_wave_in_memory(client, monkeypatch):
    sample = wav_bytes()
    def inference(payload):
        assert isinstance(payload, bytearray)
        assert payload == sample
        return "I need help with an invoice."
    monkeypatch.setattr(client.app.state.parakeet, "transcribe", inference)
    response = client.post("/transcribe", headers={**AUTH, "Content-Type": "audio/wav"}, content=sample)
    assert response.json() == {"text": "I need help with an invoice."}


@pytest.mark.parametrize(("status", "detail"), [
    (403, {"code": "model_licence_required"}),
    (400, "PocketTTS license not accepted. Open Model Catalogue."),
])
def test_synthesis_surfaces_upstream_licence_error(client, status, detail):
    client.app.state.client = httpx.AsyncClient(
        transport=httpx.MockTransport(lambda _: httpx.Response(
            status, json={"detail": detail}
        )),
    )
    response = client.post("/synthesize", headers=AUTH, json={"voice_id": "clinic_voice", "text": "Hello"})
    assert response.status_code == 424


def test_private_routes_require_bearer(client):
    assert client.get("/voices").status_code == 401
    assert client.get("/ready").status_code == 401


def test_ready_requires_both_inference_paths(client, monkeypatch):
    assert client.get("/health").json()["model_loaded"] is True
    assert client.get("/ready", headers=AUTH).status_code == 503
    monkeypatch.setattr(client.app.state.parakeet, "transcribe", lambda _: "Billing, please.")
    assert client.post("/transcribe", headers={**AUTH, "Content-Type": "audio/wav"}, content=wav_bytes()).status_code == 200
    assert client.get("/ready", headers=AUTH).status_code == 503
    assert client.post("/synthesize", headers=AUTH, json={"voice_id": "clinic_voice", "text": "Hello"}).status_code == 200
    assert client.get("/ready", headers=AUTH).json() == {
        "voices_available": True, "transcription_verified": True, "synthesis_verified": True,
    }
