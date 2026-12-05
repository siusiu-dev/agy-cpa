'use strict';

// shortcut: offsets are pinned to agy 1.5.24; re-inspect before supporting another build.
const base = Process.mainModule.base;
const branch = base.add(0x265426e);
const expected = [0x48, 0x8b, 0x54, 0x24, 0x28];
const actual = new Uint8Array(branch.readByteArray(expected.length));
if (!expected.every((b, i) => actual[i] === b)) {
  throw new Error('Unexpected model-catalog instructions; refusing to patch.');
}
// Let agy construct the native Orchestrator model entries.
Memory.patchCode(branch, 5, code => {
  const writer = new X86Writer(code, {pc: branch});
  writer.putJmpAddress(base.add(0x26542d0));
  writer.flush();
});
// Stored Orchestrator/worker IDs need existing metadata when rebuilding slash commands.
const lookup = base.add(0x1393240);
const thunk = Memory.alloc(Process.pageSize, {near: lookup, maxDistance: 0x7fffffff});
Memory.patchCode(thunk, 128, code => {
  const writer = new X86Writer(code, {pc: thunk});
  writer.putBytes([0x81, 0xf9, 0x83, 0x06, 0, 0, 0x75, 5, 0xb9, 0xbb, 5, 0, 0]);
  writer.putBytes([0x81, 0xf9, 0x85, 0x06, 0, 0, 0x75, 5, 0xb9, 0xb5, 5, 0, 0]);
  const relocator = new X86Relocator(lookup, writer);
  let size = 0;
  while (size < 10) size = relocator.readOne();
  relocator.writeAll();
  writer.putJmpAddress(lookup.add(size));
  writer.flush();
});
Memory.patchCode(lookup, 10, code => {
  const writer = new X86Writer(code, {pc: lookup});
  writer.putJmpAddress(thunk);
  writer.putNopPadding(5);
  writer.flush();
});
send({ready: true});
