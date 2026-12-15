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
DEFAULTS = {'storage_dir': '/data/pilot-voicemail', 'group_extension': '9899'}
PROXY = re.compile(r'^\[[ \t]*proxy[ \t]*\][ \t]*(?:#[^\n]*)?\n', re.MULTILINE)
NEXT_TABLE = re.compile(r'^\s*\[', re.MULTILINE)
ADDONS = re.compile(r'^([ \t]*addons[ \t]*=[ \t]*)\[[^\]]*\]', re.MULTILINE)


def configured_text(text):
    current = tomllib.loads(text)
    expected = copy.deepcopy(current)
    addons = expected['proxy'].setdefault('addons', [])
    if NAME not in addons:
        addons.append(NAME)
        header = PROXY.search(text)
        if header is None:
            raise ValueError('expected a [proxy] table')
        after_proxy = text[header.end():]
        next_header = NEXT_TABLE.search(after_proxy)
        stop = header.end() + next_header.start() if next_header else len(text)
        table = text[header.end():stop]
        if 'addons' in current['proxy']:
            table, count = ADDONS.subn(lambda found: found[1] + json.dumps(addons), table, count=1)
            if count != 1:
                raise ValueError('could not locate the existing proxy add-on list')
        else:
            table = 'addons = ' + json.dumps(addons) + '\n' + table
        text = text[:header.end()] + table + text[stop:]

    options = expected.setdefault('addons', {})
    if NAME not in options:
        options[NAME] = DEFAULTS
        text = text.rstrip('\n') + '\n\n[addons.pilot_voicemail]\n'
        for key, value in DEFAULTS.items():
            text += f'{key} = {json.dumps(value)}\n'
    if tomllib.loads(text) != expected:
        raise ValueError('configuration validation failed')
    return text


def main():
    current = CONFIG.read_text()
    updated = configured_text(current)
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
    print('Pilot Voicemail enabled in the existing RustPBX configuration', flush=True)


if __name__ == '__main__':
    main()
