"""Narrow PBX speech contract over VoiceStudio TTS and local Parakeet ASR."""
from __future__ import annotations

import asyncio
import hmac
import io
import json
import os
import re
import wave
from contextlib import asynccontextmanager
from dataclasses import dataclass
from urllib.parse import urlsplit

import httpx
from fastapi import FastAPI, Header, HTTPException, Request
from fastapi.responses import JSONResponse, Response
from pydantic import BaseModel, Field

from .asr import Parakeet


@dataclass(frozen=True)
class Settings:
    bearer: str
    voice_url: str
    voice_key: str
    voice_engine: str
    max_text: int
    max_wav_bytes: int
    max_audio_seconds: int
    timeout_seconds: float
    synthesis_concurrency: int
    transcription_concurrency: int

    @classmethod
    def from_env(cls) -> "Settings":
        def positive(name: str, default: str) -> int:
            value = int(os.getenv(name, default))
            if value < 1:
                raise RuntimeError(f"{name} must be positive")
            return value
        bearer = os.getenv("RECEPTIONIST_BEARER_TOKEN", "")
        voice_key = os.getenv("VOICESTUDIO_API_KEY", "")
        if len(bearer) < 32 or not voice_key.strip():
            raise RuntimeError("RECEPTIONIST_BEARER_TOKEN (32+ chars) and VOICESTUDIO_API_KEY are required")
        voice_url = os.getenv("VOICESTUDIO_URL", "http://voicestudio:3900").rstrip("/")
        url = urlsplit(voice_url)
        if (
            url.scheme not in {"http", "https"} or url.path or url.query or url.fragment
            or url.username is not None or url.password is not None
            or not re.fullmatch(r"voicestudio|127\.0\.0\.1|srv-captain--[a-z0-9-]+", url.hostname or "")
        ):
            raise RuntimeError("VOICESTUDIO_URL must point to the private VoiceStudio service")
        return cls(bearer, voice_url, voice_key, os.getenv("VOICESTUDIO_ENGINE", ""),
                   positive("RECEPTIONIST_MAX_TEXT_CHARS", "2000"), positive("RECEPTIONIST_MAX_WAV_BYTES", "2097152"),
                   positive("RECEPTIONIST_MAX_AUDIO_SECONDS", "12"), float(positive("RECEPTIONIST_REQUEST_TIMEOUT_SECONDS", "7")),
                   positive("RECEPTIONIST_MAX_CONCURRENT_SYNTHESIS", "1"), positive("RECEPTIONIST_MAX_CONCURRENT_TRANSCRIPTIONS", "1"))


class SynthesizeRequest(BaseModel):
    voice_id: str = Field(min_length=1, max_length=128, pattern=r"^[A-Za-z0-9_-]+$")
    text: str = Field(min_length=1)


def _authorized(authorization: str | None, settings: Settings) -> None:
    if not hmac.compare_digest((authorization or "").encode(), f"Bearer {settings.bearer}".encode()):
        raise HTTPException(status_code=401, detail="unauthorized", headers={"WWW-Authenticate": "Bearer"})


def _wav_duration_seconds(payload: bytes) -> float:
    try:
        with wave.open(io.BytesIO(payload), "rb") as wav:
            if (wav.getnchannels() != 1 or wav.getsampwidth() != 2
                or wav.getframerate() not in {8000, 16000, 24000, 32000, 48000}):
                raise wave.Error("invalid wav")
            return wav.getnframes() / wav.getframerate()
    except (wave.Error, EOFError) as exc:
        raise HTTPException(status_code=415, detail="audio must be a valid WAV") from exc


@asynccontextmanager
async def lifespan(app: FastAPI):
    settings = Settings.from_env()
    app.state.settings = settings
    app.state.parakeet = Parakeet()
    # Load and exercise the model before the HTTP listener accepts live speech.
    await asyncio.to_thread(app.state.parakeet.warmup)
    # VoiceStudio's server-mode authentication accepts its OMNIVOICE_API_KEY as
    # an Authorization Bearer credential (not an invented adapter header).
    app.state.client = httpx.AsyncClient(trust_env=False, timeout=httpx.Timeout(settings.timeout_seconds), headers={"Authorization": f"Bearer {settings.voice_key}"})
    app.state.synthesis = asyncio.Semaphore(settings.synthesis_concurrency)
    app.state.transcription = asyncio.Semaphore(settings.transcription_concurrency)
    app.state.transcription_verified = False
    app.state.synthesis_verified = False
    yield
    await app.state.client.aclose()


app = FastAPI(title="RustPBX receptionist service", docs_url=None, redoc_url=None, openapi_url=None, lifespan=lifespan)


@app.exception_handler(httpx.HTTPError)
async def upstream_error(_: Request, __: httpx.HTTPError):
    return JSONResponse(status_code=503, content={"detail": "speech backend unavailable"})


@app.get("/health")
async def health():
    return {"status": "ok", "asr": "offline-parakeet-cpu", "model_loaded": app.state.parakeet.model is not None}


@app.get("/ready")
async def readiness(authorization: str | None = Header(default=None)):
    _authorized(authorization, app.state.settings)
    response = await app.state.client.get(f"{app.state.settings.voice_url}/profiles")
    response.raise_for_status()
    profiles = response.json()
    status = {
        "voices_available": bool(selectable_voices(profiles, app.state.settings.voice_engine)),
        "transcription_verified": app.state.transcription_verified,
        "synthesis_verified": app.state.synthesis_verified,
    }
    return JSONResponse(status_code=200 if all(status.values()) else 503, content=status)


async def read_bounded(response: httpx.Response, limit: int) -> bytes:
    payload = bytearray()
    async for chunk in response.aiter_bytes():
        if len(payload) + len(chunk) > limit:
            raise HTTPException(status_code=413, detail="speech response exceeds its limit")
        payload.extend(chunk)
    return bytes(payload)


POCKETTTS_DEFAULT_VOICE = "__pockettts_default__"


def selectable_voices(profiles, engine: str):
    if not isinstance(profiles, list):
        raise HTTPException(status_code=503, detail="speech backend returned invalid profiles")
    voices = [
        {"id": str(item["id"]), "name": str(item["name"])}
        for item in profiles
        if isinstance(item, dict) and item.get("id") and item.get("name")
        and item["id"] != POCKETTTS_DEFAULT_VOICE
    ]
    if engine == "pockettts":
        voices.insert(0, {"id": POCKETTTS_DEFAULT_VOICE, "name": "PocketTTS built-in voice"})
    return voices


@app.get("/voices")
async def voices(authorization: str | None = Header(default=None)):
    _authorized(authorization, app.state.settings)
    response = await app.state.client.get(f"{app.state.settings.voice_url}/profiles")
    response.raise_for_status()
    return selectable_voices(response.json(), app.state.settings.voice_engine)


@app.post("/synthesize", response_class=Response)
async def synthesize(body: SynthesizeRequest, authorization: str | None = Header(default=None)):
    settings = app.state.settings
    _authorized(authorization, settings)
    if len(body.text) > settings.max_text:
        raise HTTPException(status_code=413, detail="text exceeds configured limit")
    if app.state.synthesis.locked():
        raise HTTPException(status_code=503, detail="synthesis at capacity")
    form = {"text": body.text, "profile_id": body.voice_id, "wav_bits": "16", "max_chunk_chars": "0"}
    if body.voice_id == POCKETTTS_DEFAULT_VOICE:
        if settings.voice_engine != "pockettts":
            raise HTTPException(status_code=422, detail="PocketTTS built-in voice is disabled")
        del form["profile_id"]
    if settings.voice_engine:
        form["engine"] = settings.voice_engine
    async with app.state.synthesis:
        async with app.state.client.stream(
            "POST", f"{settings.voice_url}/generate", data=form,
        ) as response:
            if response.status_code in {400, 403}:
                app.state.synthesis_verified = False
                try:
                    problem = json.loads(await read_bounded(response, 16_384)).get("detail")
                except (ValueError, AttributeError):
                    problem = None
                license_required = (
                    isinstance(problem, dict) and problem.get("code") == "model_licence_required"
                ) or (
                    isinstance(problem, str)
                    and "license not accepted" in problem.casefold()
                )
                if license_required:
                    raise HTTPException(status_code=424, detail="the VoiceStudio engine requires model licence approval")
                raise HTTPException(status_code=502, detail="VoiceStudio denied synthesis")
            response.raise_for_status()
            wav = await read_bounded(response, settings.max_wav_bytes)
            history_id = response.headers.get("x-audio-id", "")
        if re.fullmatch(r"[A-Za-z0-9_-]{1,128}", history_id):
            cleanup = await app.state.client.delete(f"{settings.voice_url}/history/{history_id}")
            cleanup.raise_for_status()
    if not wav.startswith(b"RIFF") or wav[8:12] != b"WAVE":
        raise HTTPException(status_code=503, detail="speech backend did not return WAV audio")
    app.state.synthesis_verified = True
    return Response(content=wav, media_type="audio/wav")


@app.post("/transcribe")
async def transcribe(request: Request, authorization: str | None = Header(default=None)):
    settings = app.state.settings
    _authorized(authorization, settings)
    if request.headers.get("content-type") not in {"audio/wav", "audio/x-wav"}:
        raise HTTPException(status_code=415, detail="audio must be audio/wav")
    if app.state.transcription.locked():
        raise HTTPException(status_code=503, detail="transcription at capacity")
    payload = bytearray()
    async for chunk in request.stream():
        if len(payload) + len(chunk) > settings.max_wav_bytes:
            raise HTTPException(status_code=413, detail="audio exceeds configured byte limit")
        payload.extend(chunk)
    if not 0 < _wav_duration_seconds(payload) <= settings.max_audio_seconds:
        raise HTTPException(status_code=413, detail="audio exceeds configured duration limit")
    if app.state.transcription.locked():
        raise HTTPException(status_code=503, detail="transcription at capacity")
    await app.state.transcription.acquire()

    async def infer():
        try:
            return await asyncio.to_thread(app.state.parakeet.transcribe, payload)
        finally:
            app.state.transcription.release()

    job = asyncio.create_task(infer())
    job.add_done_callback(lambda task: None if task.cancelled() else task.exception())
    try:
        text = await asyncio.wait_for(asyncio.shield(job), settings.timeout_seconds)
    except TimeoutError:
        app.state.transcription_verified = False
        raise HTTPException(status_code=504, detail="transcription timed out") from None
    except Exception:
        app.state.transcription_verified = False
        raise HTTPException(status_code=503, detail="local transcription unavailable") from None
    if text:
        app.state.transcription_verified = True
    return {"text": text}
