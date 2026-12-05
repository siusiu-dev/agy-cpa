"""Validate updated binaries by symbols and code shape, without running them."""
import os
from pathlib import Path
import tempfile
import unittest

from compatibility import inspect_binary

BINARY = Path(os.environ['LOCALAPPDATA']) / 'agy/bin/agy.exe'


class CompatibilityTest(unittest.TestCase):
    def test_installed_binary_resolves_all_native_hook_sites(self):
        layout = inspect_binary(BINARY)
        self.assertLess(layout['catalog'], layout['catalog_target'])
        self.assertEqual(len(layout['patches']), 5)
        self.assertGreater(layout['child_offset'], 0)
        self.assertEqual(layout['child_offset'] % 8, 0)

    def test_previous_build_remains_supported(self):
        previous = list(BINARY.parent.glob('agy.exe.*.old'))
        if not previous:
            self.skipTest('No previous installed agy build available.')
        for binary in previous:
            with self.subTest(binary=binary.name):
                self.assertEqual(len(inspect_binary(binary)['patches']), 5)

    def test_changed_instructions_are_rejected_even_with_original_symbols(self):
        layout = inspect_binary(BINARY)
        patch = next(patch for patch in layout['patches'] if patch['rva'] == layout['preconditions'])
        with tempfile.TemporaryDirectory(prefix='agy-code-shape-') as tmp:
            changed = Path(tmp) / 'changed.exe'
            changed.write_bytes(BINARY.read_bytes())
            with changed.open('r+b') as file:
                file.seek(patch['file_offset'])
                file.write(b'\xcc' * len(bytes.fromhex(patch['expected'])))
            with self.assertRaisesRegex(ValueError, 'Unsupported agy binary'):
                inspect_binary(changed)

    def test_missing_required_symbol_is_rejected(self):
        with tempfile.TemporaryDirectory(prefix='agy-missing-symbol-') as tmp:
            changed = Path(tmp) / 'missing-symbol.exe'
            data = BINARY.read_bytes()
            symbol = b'google3/third_party/jetski/cortex/core/planexecute/planexecute.checkPreconditions\0'
            data = data.replace(symbol, b'x' * (len(symbol) - 1) + b'\0', 1)
            changed.write_bytes(data)
            with self.assertRaisesRegex(ValueError, 'missing Go symbol'):
                inspect_binary(changed)

    def test_malformed_executable_is_rejected(self):
        with tempfile.TemporaryDirectory(prefix='agy-format-') as tmp:
            binary = Path(tmp) / 'invalid.exe'
            binary.write_bytes(b'MZ' + bytes(256))
            with self.assertRaisesRegex(ValueError, 'Unsupported agy binary'):
                inspect_binary(binary)


if __name__ == '__main__':
    unittest.main()
