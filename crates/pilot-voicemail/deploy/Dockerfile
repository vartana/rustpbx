# Build from the repository root.
FROM public.ecr.aws/docker/library/rust:1.100.1-bookworm@sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85 AS pbx-build
RUN apt-get update && apt-get install -y --no-install-recommends cmake pkg-config libopus-dev libssl-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/build/target \
    cargo build --locked --release -p pilot-voicemail && \
    install -m 0755 target/release/pilot-voicemail /tmp/rustpbx && strip /tmp/rustpbx

FROM public.ecr.aws/docker/library/golang:1.26-bookworm@sha256:3b99e9aac875be108f84977411858dff8155b1ee26f154a4c025139f7b3353ff AS cipher-build
WORKDIR /build
COPY crates/pilot-voicemail/deploy/cipher.go .
RUN CGO_ENABLED=0 go build -trimpath -ldflags='-s -w' -o /out/rustpbx-cipher ./cipher.go

FROM ghcr.io/restsend/rustpbx@sha256:2707982a572741c356d87ff0b785bfdd806b96b0d599dd59a7d5f5cbf075ee69
RUN apt-get update && apt-get install -y --no-install-recommends python3 && rm -rf /var/lib/apt/lists/*
COPY --from=pbx-build /tmp/rustpbx /app/rustpbx
COPY --from=cipher-build /out/rustpbx-cipher /usr/local/bin/rustpbx-cipher
COPY templates/console/layout.html templates/console/login.html \
    templates/console/sip_trunk_detail.html /app/templates/console/
COPY locales/*.toml /app/locales/
COPY static/branding/rayahq-mark.svg /app/static/branding/rayahq-mark.svg
COPY crates/pilot-voicemail/assets/templates /app/templates/pilot_voicemail
COPY crates/pilot-voicemail/assets/templates /app/templates/ai_receptionist
COPY crates/pilot-voicemail/deploy/configure.py /usr/local/lib/pilot-voicemail/configure.py
COPY --chmod=0755 crates/pilot-voicemail/deploy/start-rustpbx-cipher.sh /usr/local/bin/start-rustpbx-cipher
COPY --chmod=0755 crates/pilot-voicemail/deploy/start.sh /usr/local/bin/start-pilot-voicemail
ENTRYPOINT ["/usr/local/bin/start-pilot-voicemail"]
