# AI Receptionist on CapRover

The existing RustPBX image includes the add-on. A private speech adapter runs Parakeet TDT v3 INT8 on CPU and calls a second private app running the official Linux/amd64 Voice Studio backend for text-to-speech. RustPBX classifies the transcript against the published profile, validates each destination, and reuses its queue dialing machinery. All inference runs on the CapRover host. Extensions and static queues with explicit local members are eligible. The receptionist applies its own approved fallback, so queue redirects, callback settings, and dynamic skill groups cannot send the caller outside its policy.

## Private staging on CapRover

Build both speech apps from this directory as the archive root. Use
`./captain-definition.voicestudio` as the Voice Studio app's Captain Definition
path and `./captain-definition` for the Parakeet adapter. Use the repository root
and its own `./captain-definition` for the isolated PBX app. The packages contain
source and build metadata. Set service keys in CapRover environment variables.

Create deployment archives from a committed revision without including local
credentials or build outputs:

```sh
git archive --format=tar --output=/tmp/rustpbx-speech-staging.tar \
  HEAD:crates/pilot-voicemail/receptionist-service
git archive --format=tar --output=/tmp/rustpbx-pbx-staging.tar HEAD
```

Use the speech archive for both private speech apps. Use the PBX archive only
for the isolated staging PBX. Production rollout stays gated separately.

1. Verify the `hostinger-1` profile, host architecture and current CPU, free memory, and free storage. Measure PBX call quality and load before staging the model services. The pinned Voice Studio image is Linux/amd64 and occupies about 11.6 GB before voice models. Start with one speech session and two Parakeet threads. Set container resource limits using the measured spare capacity. Disable the receptionist if the pilot would compete with live RTP.
2. Create private apps `voice-studio` and `rustpbx-speech`. Enable **Do not expose as web app**, with zero published ports. Build `voice-studio` from `Dockerfile.voicestudio`, which pins the official Voice Studio image and PocketTTS SDK, with a persistent `/app/omnivoice_data` volume. The image sets `OMNIVOICE_DATA_DIR` to that mount so engine acceptance and saved voices survive restarts. Set `OMNIVOICE_API_KEY` to a new secret and `OMNIVOICE_ANALYTICS_DISABLED=1`. Select a Voice Studio engine approved for the intended use and provision its model and saved voices. Upstream marks the default OmniVoice weights noncommercial. The prepared CPU engine is PocketTTS. Review its model terms in the Voice Studio Model Catalogue and separately request access on the [Kyutai PocketTTS model page](https://huggingface.co/kyutai/pocket-tts). After the operator accepts the engine’s terms, the built-in PocketTTS voice can synthesize without a reference profile. Saved reference voices additionally require access to the gated weights. After that access is approved, enter a read token directly in Voice Studio’s Settings → Credentials. Select a saved voice cleared for the intended use. Provision them through a private administrative connection to Voice Studio. If one is unavailable, arrange a temporary, operator-approved HTTPS administration route with HTTP Basic auth and the Voice Studio admin key, then remove that route (and disable web exposure) before connecting RustPBX. Never prefill or bypass the engine’s licence acceptance.
3. Deploy the adapter from this directory using its `captain-definition`. Set `VOICESTUDIO_URL=http://srv-captain--voice-studio:3900`, `VOICESTUDIO_API_KEY` to the same Voice Studio key, and `RECEPTIONIST_BEARER_TOKEN` to a different random value of at least 32 characters. Set `VOICESTUDIO_ENGINE=pockettts` so previews and caller replies use the approved engine. Set container HTTP port `8080` and one replica. The image contains a pinned Parakeet INT8 export and executes offline. `GET /health` is liveness and reports whether the recognizer has loaded. Warm it with a synthetic utterance before measuring latency. From the private network, send one authenticated synthetic WAV to `POST /transcribe` and one approved greeting to `POST /synthesize`. Confirm authenticated `GET /ready` reports all three checks successful. Repeat the two probes after restarting either speech app. The Voice Studio image sets `OMNIVOICE_SIDECAR_IDLE_TIMEOUT_S=0` to keep PocketTTS loaded. With the default five-minute idle eviction, the next synthesis can exceed the call timeout. On the target host, PocketTTS took 16.2–18.4 seconds to load and produce the first greeting. The adapter timed out while the model loaded. Allow the cold load to finish, then retry before enabling the route.
4. Configure `AI_RECEPTIONIST_SPEECH_ENDPOINT=http://srv-captain--rustpbx-speech:8080` and `AI_RECEPTIONIST_SPEECH_TOKEN` on the isolated PBX app first. The startup helper adds the add-on to RustPBX using `/data/ai-receptionist`. The receptionist starts disabled. Use a fresh private database, isolated SIP/RTP ports and a test extension. For self-contained local builds, add `ai_receptionist` to `[proxy].addons`, and set `storage_dir` and `speech_endpoint` under `[addons.ai_receptionist]` in the lab TOML.
5. In the RustPBX console, create and preview the greeting, select internal handoffs, and publish the profile. Test with a newly created lab route whose application is `ai_receptionist`; use `auto_answer = false`, anchored media, and no carrier trunk. The UI accepts an IANA time zone such as `America/Phoenix`, one range per line such as `Mon 09:00-17:00`, and exceptions such as `2027-01-01 closed` or `2027-01-02 10:00-14:00`. Separate multiple same-day ranges with commas.
6. Measure speech-end-to-response latency and p95 at the planned concurrent call count, and compare RTP quality and host utilization during and after the test. Verify model turnover, fallback audio on a speech service failure, and all approved destinations. Keep the pilot DID and the existing route untouched until the owner approves the production change.

### Self-contained SIP lab

Set up a private `rustpbx-receptionist-lab` app with no published ports and
no attached production volumes. Set its Captain Definition path to
`./captain-definition.receptionist-lab` and deploy the PBX source archive.
Supply `RECEPTIONIST_REAL_HTTP_URL` as the private speech adapter service URL
and `RECEPTIONIST_REAL_HTTP_TOKEN` as its bearer secret. The container creates
a temporary PBX database and synthetic endpoints and runs the real speech
transfer and spoken-fact harnesses. The reply test compares the caller’s 8 kHz input and output audio timelines to estimate time from end of speech to the first audible answer. Inspect its `RECEPTIONIST_LAB_EXIT` line for the result, then scale
the lab to zero and clear its test token.

## Rollback

Stop assigning new calls to the receptionist in the routing console first. Disable its published profile, then allow any in-flight calls to finish. Set `AI_RECEPTIONIST_DISABLED=1` for a startup-level disable while preserving the saved profile. If application rollback is needed, restore the previous CapRover image and explicitly restore the prior environment and route configuration. Keep the existing PBX database, `/data` and `/cipher-key` mounts, TLS and SIP/RTP publications. The two private speech apps can be stopped independently without deleting their data.

## Local verification

From the repository root:

```sh
cargo test --locked -p pilot-voicemail
cargo build --locked -p pilot-voicemail
python3 crates/pilot-voicemail/tests/receptionist_call_test.py
python3 crates/pilot-voicemail/tests/local_call_test.py
VOICEMAIL_TEST_SILENCE=1 python3 crates/pilot-voicemail/tests/local_call_test.py
```

From this directory, run `python -m pytest -q tests` with the Python requirements installed. The local Compose file runs the speech adapter on loopback and the official Voice Studio image on a private container network. Set the two secrets in `.env` and use `docker compose up --build`. The adapter accepts authenticated requests at `GET /voices`, `POST /synthesize` (JSON with `voice_id` and `text`) and `POST /transcribe` (raw mono PCM WAV). It bounds the audio body and holds utterances in memory. Only published response text reaches Voice Studio, and the adapter deletes generated history items identified by the backend. The SIP tests use a deterministic speech test double. For real inference, send a synthetic utterance through the adapter with Voice Studio ready, and record latency and tested capacity separately.

To test real Parakeet before installing a Voice Studio model, run the same
receptionist SIP harness with `PARAKEET_HTTP_URL=http://127.0.0.1:8080/transcribe`
and provide the adapter bearer secret through `PARAKEET_HTTP_TOKEN`. This mode
uses macOS `say` or `espeak` plus FFmpeg for 8 kHz speech. It checks an extension
transfer and a Billing queue transfer with real Parakeet and deterministic
greeting playback.

Set `RECEPTIONIST_REAL_HTTP_URL` to the loopback adapter base URL and
`RECEPTIONIST_REAL_HTTP_TOKEN` to its bearer secret for a test with both real
engines. The CapRover lab can use a private service hostname in place of loopback. The harness previews the exact configured greeting, checks that
audible audio reaches each caller, and answers the extension 9901 and Billing
queue test calls. This mode selects the built-in PocketTTS voice.

### Verified local baseline

With the local Linux Parakeet container capped at 2 CPU cores and 2 GiB,
seven 8 kHz µ-law test phrases returned the expected extension, name, or
request keywords. Warmed HTTP transcription took 89 ms median and 176 ms p95
(nearest-rank, seven samples). Four pairs of overlapping requests each produced
one successful transcript and one HTTP 503. The adapter used approximately
946 MiB after the benchmark. The two real-Parakeet SIP scenarios both rang their
approved destination. The greeting and other TTS in those SIP scenarios came
from the test double. These results are local transcription measurements, not
CapRover capacity or speech-to-first-audible-response measurements.

### Verified CapRover CPU baseline

On the existing Linux x86-64 CapRover node, the private
`rustpbx-parakeet-bench` app ran the pinned Parakeet model against four synthetic
8 kHz µ-law utterances with 2 CPU cores and 2 GiB available to the container.
All 20 warm decodes matched the expected extension, name, or topic. Decoder
latency was 271 ms median and 403 ms p95, with 1,023 MiB peak process RSS. The
20.3-second first decode includes model loading. The adapter now warms Parakeet
before accepting HTTP requests. Use liveness startup allowances above the
observed cold-start time.

A separate private overlay probe verified license acceptance and the saved
test profile's visibility, recognized extension 9901 through the adapter, and
received five real built-in PocketTTS WAVs. Warm synthesis took 1,255 ms median
and 1,381 ms p95 with 2 CPU cores and 4 GiB allocated to Voice Studio. Adapter
readiness returned HTTP 200 after both engines had succeeded. After a service
restart, the license and saved test profile remained available from the mounted
data directory. The warm synthesis probe took 1.11 seconds after that restart. A saved
reference voice also requires Hugging Face access to the gated weights.

In an overlap probe, three pairs of transcription requests each returned
one success and one HTTP 503. Two warmed pairs of synthesis requests also
returned one success and one HTTP 503. After the original five-minute idle
window, the first synthesis timed out at seven seconds. The deployment now
keeps the sidecar loaded. During that probe the node reported 21,103 MiB
available memory and a 2.31 one-minute load average. These are host snapshots
and HTTP concurrency checks.

The transcription benchmark ran one inference at a time, with no SIP or TTS. The benchmark
app was scaled to zero after collecting measurements.

The separate RustPBX lab ran PCMU with SRTP against the two private speech
apps. It verified the exact greeting preview, caller playback, the transfer to
9901 and the Billing queue transfer to 9902. Six serial fact calls returned the
configured address and hours. Time from the end of synthetic caller speech
to the first audible answer was 3.20 seconds median and 3.46 seconds p95 on the
test media timelines. These results cover one caller at a time. Higher SIP
concurrency and live RTP quality remain unmeasured. Local SIP tests with a
speech test double covered offline, external-destination refusal, and speech
service failure. The locked Rust tests, Python adapter tests, and local
voicemail and silence regressions passed.

The live RustPBX app remained on CapRover release 23. The lab was scaled to
zero and its temporary token removed. Before a production release, record
the current app revision and active calls again. CapRover release 23 was the
rollback point at the time of this test.
