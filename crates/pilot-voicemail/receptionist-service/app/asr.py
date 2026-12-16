"""Offline CPU inference with an INT8 export of NVIDIA Parakeet TDT v3."""
import io
import os
from pathlib import Path
import wave


class Parakeet:
    def __init__(self):
        self.model = None

    def transcribe(self, payload: bytes) -> str:
        import numpy as np
        import sherpa_onnx

        if self.model is None:
            directory = Path(os.getenv("PARAKEET_MODEL_DIR", "/models/parakeet"))
            self.model = sherpa_onnx.OfflineRecognizer.from_transducer(
                encoder=str(directory / "encoder.int8.onnx"),
                decoder=str(directory / "decoder.int8.onnx"),
                joiner=str(directory / "joiner.int8.onnx"),
                tokens=str(directory / "tokens.txt"),
                model_type="nemo_transducer",
                provider="cpu",
                num_threads=2,
            )
        with wave.open(io.BytesIO(payload), "rb") as wav:
            rate = wav.getframerate()
            samples = np.frombuffer(wav.readframes(wav.getnframes()), dtype="<i2").astype(np.float32) / 32768
        stream = self.model.create_stream()
        stream.accept_waveform(rate, samples)
        self.model.decode_stream(stream)
        return stream.result.text.strip()
