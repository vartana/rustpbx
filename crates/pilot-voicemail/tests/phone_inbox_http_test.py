"""Exercise the native phone inbox with a local PBX and synthetic voicemails."""

import json
from pathlib import Path
import secrets
import tempfile
import uuid

from local_call_test import Lab, greeting_fixture


def check_phone_inbox(lab):
    phone = "/api/pilot-voicemail/phone"
    tokens = {extension: secrets.token_urlsafe(32) for extension in ("9901", "9902")}

    def fetch(path, extension, token, expected=200, method="GET"):
        return lab.http(
            path, method=method, expected=expected, anonymous=True, csrf=False,
            extra_headers={"Authorization": f"Bearer {token}", "X-RayaHQ-Extension": extension},
        )

    lab.start(create_admin=True)
    fetch(phone, "9901", tokens["9901"], expected=401)
    lab.close()
    recordings = {
        key: (str(uuid.uuid4()), greeting_fixture(frequency))
        for key, frequency in (("9901", 430), ("9902", 540), ("group", 620))
    }
    for key, (message_id, wav) in recordings.items():
        (lab.root / "mail" / key / f"{message_id}.wav").write_bytes(wav)
    lab.start(phone_grants=tokens)

    lab.http(phone, expected=401, anonymous=True)
    fetch("/api/pilot-voicemail", "9901", tokens["9901"], expected=401)
    fetch(phone, "9901", tokens["9902"], expected=401)

    for extension, other in (("9901", "9902"), ("9902", "9901")):
        token = tokens[extension]
        mailboxes = json.loads(fetch(phone, extension, token))["mailboxes"]
        assert [box["key"] for box in mailboxes] == [extension, "group"]
        for box in mailboxes:
            key = box["key"]
            message_id, wav = recordings[key]
            assert [message["id"] for message in box["messages"]] == [message_id]
            assert fetch(f"{phone}/{key}/messages/{message_id}", extension, token) == wav
        own_id = recordings[extension][0]
        other_id = recordings[other][0]
        fetch(f"{phone}/{other}/messages/{other_id}", extension, token, expected=404)
        fetch(f"{phone}/{extension}/messages/{own_id}", other, token, expected=401)
        fetch(f"{phone}/{extension}/messages/{own_id}", extension, token, expected=405, method="DELETE")

    assert set(lab.inbox()) == {"9901", "9902", "group"}
    log = lab.log.read_text()
    assert all(token not in log for token in tokens.values()), "Bearer token reached the PBX log"


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="pilot-voicemail-phone-http-") as scratch:
        test_lab = Lab(Path(scratch))
        try:
            check_phone_inbox(test_lab)
            print("Phone inbox HTTP authorization, list, and playback passed")
        finally:
            test_lab.close()
