# Pilot Voicemail

Pilot Voicemail adds separate mailboxes for extensions 9901 and 9902 and a
shared mailbox for their ring group. In the RustPBX console, administrators
can enable each mailbox, choose a timeout of 1 to 10 rings, and play or delete
messages. Each mailbox also has its own greeting. Upload up to 60 seconds of
audio, preview it, or restore the default greeting. Mailboxes start enabled at four rings. Each ring represents about
six seconds of waiting. Busy or unregistered phones are skipped. The enabled
mailbox answers immediately when every destination is unavailable.
After answering, the PBX sends 600 ms of silent audio before the greeting so
phones can switch from ringback to received audio. This applies to both
shared and custom greetings. Preview audio and stored files are unchanged.
Recording starts only when playback of the greeting and beep finishes.

After the beep, eight seconds without caller audio ends the call without
saving an empty message. Once caller audio qualifies, five seconds of
silence ends the call and saves the message. The 120-second limit still
applies. Only incoming audio counts. The detector looks for 60 ms of audio
above about −48 dBFS, allowing gaps up to 180 ms. Sustained background
noise can count as speech, and very quiet speech can be missed.

The group extension defaults to 9899 in the CapRover image. Set
`group_extension` to an unused short extension when installing separately.

## Build and test

From the repository root, build the optional binary and run its local SIP
suite. The suite uses Baresip, Python 3.11 or later, synthetic audio and
extensions, and a temporary database.

```sh
cargo build --locked -p pilot-voicemail
python3 crates/pilot-voicemail/tests/local_call_test.py
```

Set `VOICEMAIL_TEST_SILENCE=1` to run the silent and paused caller tests separately.
Set `BARESIP_MODULES` and `BARESIP_AUDIO` for non-Homebrew installations.
Set `VOICEMAIL_TEST_DATABASE_LOCATOR=1` to test the SQLite registration
backend. The test uses a private address on the same machine and a loopback
HTTP console. `VOICEMAIL_TEST_SIP_HOST` overrides the test SIP address.

For a standalone installation, launch `target/debug/pilot-voicemail` using
your existing RustPBX configuration. Add `pilot_voicemail` to the existing
`[proxy].addons` list and include the following section.

```toml
[addons.pilot_voicemail]
storage_dir = "/data/pilot-voicemail"
group_extension = "9899"
```

The storage directory must be writable and persistent. A packaged installation
places the add-on template in `templates/pilot_voicemail` under the RustPBX
working directory, alongside the regular console templates.

## CapRover

Build the image from the repository root.

```sh
docker buildx build --platform linux/amd64 --load \
  -f crates/pilot-voicemail/deploy/Dockerfile -t rustpbx-pilot:local .
```

Push the image to a registry the CapRover host can access and deploy it using
its registry-qualified name. For a Git or source archive
deployment, keep the Captain Definition path at `./captain-definition`.
The definition at the repository root builds the Pilot Voicemail image.

Mount persistent volumes at `/data` and `/cipher-key`. Provide the existing
RustPBX config at `/data/config.toml`. The image adds the voicemail settings
on first boot and keeps a copy of the previous config in the data volume.
The bundled field cipher listens privately on loopback. Keep the existing
key volume attached when replacing an instance that already uses the cipher.
Set `RUSTPBX_TLS_SERVER_NAME` to your SIP DNS hostname if the wrapper needs
to create its first SIP TLS certificate.

Set CapRover's HTTP container port to the RustPBX console port, usually 8080.
Use the app's configured SIP and RTP ports for telephony. For a rehearsal,
use fresh volumes, separate ports, and test extensions.

A carrier call routed directly to extension 9901 or 9902 follows that
extension’s voicemail settings. To send a specific DID to the shared group, add an explicit
`[addons.pilot_voicemail.group_inbound]` section matches the named inbound
trunk and the NANP DID. Use the `trunk` and `did` keys in that section and
restart RustPBX after changing it. Remove the section and restart to return
the DID to its ordinary route. Mailbox settings and messages stay on the
data volume.
