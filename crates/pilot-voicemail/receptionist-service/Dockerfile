# syntax=docker/dockerfile:1.7
# The model revision is deliberately immutable. Build downloads it once; runtime is offline.
FROM python:3.11.11-slim-bookworm AS model
ARG PARAKEET_REVISION=2bda32ec70b097a55adaa07d9a7173915b43cc78
RUN pip install --no-cache-dir huggingface_hub==0.30.2 \
 && python -c "from huggingface_hub import snapshot_download; snapshot_download('csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8', revision='${PARAKEET_REVISION}', local_dir='/model', allow_patterns=['*.onnx', 'tokens.txt'])"

FROM python:3.11.11-slim-bookworm
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1 \
    HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 \
    CUDA_VISIBLE_DEVICES="" NVIDIA_VISIBLE_DEVICES=void \
    OMP_NUM_THREADS=2 MKL_NUM_THREADS=2
WORKDIR /service
RUN apt-get update && apt-get install -y --no-install-recommends libgomp1 \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --create-home receptionist
COPY requirements.txt .
RUN pip install --no-cache-dir --requirement requirements.txt
COPY --from=model /model/*.onnx /model/tokens.txt /models/parakeet/
COPY app ./app
USER 10001
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=3s --start-period=45s --retries=3 CMD python -c "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8080/health', timeout=2).read()"
CMD ["uvicorn", "app.main:app", "--host", "0.0.0.0", "--port", "8080", "--no-access-log", "--log-level", "warning"]
