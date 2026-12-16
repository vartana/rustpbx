"""Enable the tested add-on in the existing RustPBX configuration."""

import copy
import json
import os
from pathlib import Path
import re
import tempfile
import tomllib


CONFIG = Path('/data/config.toml')
NAME = 'pilot_voicemail'
RECEPTIONIST = 'ai_receptionist'
DEFAULTS = {'storage_dir': '/data/pilot-voicemail', 'group_extension': '9899'}
PROXY = re.compile(r'^\[[ \t]*proxy[ \t]*\][ \t]*(?:#[^\n]*)?\n', re.MULTILINE)
NEXT_TABLE = re.compile(r'^\s*\[', re.MULTILINE)
ADDONS = re.compile(r'^([ \t]*addons[ \t]*=[ \t]*)\[[^\]]*\]', re.MULTILINE)


def configured_text(text, receptionist_endpoint=None, disable_receptionist=False):
    current = tomllib.loads(text)
    expected = copy.deepcopy(current)
    proxy = expected['proxy']
    addons = proxy.setdefault('addons', [])
    desired = [NAME] + ([RECEPTIONIST] if receptionist_endpoint and not disable_receptionist else [])
    missing = [name for name in desired if name not in addons]
    remove_receptionist = disable_receptionist and RECEPTIONIST in addons
    options = expected.setdefault('addons', {})
    add_options = NAME not in options
    if add_options:
        options[NAME] = DEFAULTS

    header = PROXY.search(text)
    if header is None:
        raise ValueError('expected a [proxy] table')
    after_proxy = text[header.end():]
    next_header = NEXT_TABLE.search(after_proxy)
    stop = header.end() + next_header.start() if next_header else len(text)
    table = text[header.end():stop]
    if missing or remove_receptionist:
        if remove_receptionist:
            addons[:] = [name for name in addons if name != RECEPTIONIST]
        addons.extend(missing)
        if 'addons' in current['proxy']:
            table, count = ADDONS.subn(lambda found: found[1] + json.dumps(addons), table, count=1)
            if count != 1:
                raise ValueError('could not locate the existing proxy add-on list')
        else:
            table = 'addons = ' + json.dumps(addons) + '\n' + table

    # Core voicemail and Pilot Voicemail read the same persisted file.
    # Leave explicitly configured PBX greetings and per-route overrides in place.
    if 'voicemail_greeting' not in proxy:
        storage = options[NAME].get('storage_dir', DEFAULTS['storage_dir'])
        proxy['voicemail_greeting'] = str(Path(storage) / 'default-greeting.wav')
        table = 'voicemail_greeting = ' + json.dumps(proxy['voicemail_greeting']) + '\n' + table
    text = text[:header.end()] + table + text[stop:]

    if add_options:
        text = text.rstrip('\n') + '\n\n[addons.pilot_voicemail]\n'
        for key, value in DEFAULTS.items():
            text += f'{key} = {json.dumps(value)}\n'
    if receptionist_endpoint and not disable_receptionist and RECEPTIONIST not in options:
        options[RECEPTIONIST] = {
            'storage_dir': '/data/ai-receptionist',
            'speech_endpoint': receptionist_endpoint,
        }
        text = text.rstrip('\n') + '\n\n[addons.ai_receptionist]\n'
        for key, value in options[RECEPTIONIST].items():
            text += f'{key} = {json.dumps(value)}\n'
    if tomllib.loads(text) != expected:
        raise ValueError('configuration validation failed')
    return text


def main():
    current = CONFIG.read_text()
    updated = configured_text(
        current,
        os.environ.get('AI_RECEPTIONIST_SPEECH_ENDPOINT'),
        os.environ.get('AI_RECEPTIONIST_DISABLED') == '1',
    )
    if updated == current:
        return
    with tempfile.NamedTemporaryFile(dir=CONFIG.parent, prefix='.pilot-voicemail-',
                                     delete=False, mode='w') as out:
        staged = Path(out.name)
        try:
            out.write(updated)
            out.flush()
            os.fsync(out.fileno())
            try:
                os.link(CONFIG, CONFIG.with_suffix('.pre-pilot-voicemail.toml'))
            except FileExistsError:
                pass
            os.replace(staged, CONFIG)
        finally:
            staged.unlink(missing_ok=True)
    configured = tomllib.loads(updated)
    print('Pilot Voicemail configured. PBX-wide greeting: '
          + configured['proxy']['voicemail_greeting'], flush=True)


if __name__ == '__main__':
    main()
