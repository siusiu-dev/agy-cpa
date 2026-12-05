'use strict';

const base = Process.mainModule.base;
// Validate every patch before changing any instructions in the suspended process.
for (const patch of layout.guards) {
  const expected = patch.expected.match(/../g).map(byte => parseInt(byte, 16));
  const actual = new Uint8Array(base.add(patch.rva).readByteArray(expected.length));
  if (!expected.every((byte, index) => actual[index] === byte)) {
    throw new Error('agy changed after inspection; refusing to patch.');
  }
}
const displacement = value => [value & 255, (value >>> 8) & 255, (value >>> 16) & 255, value >>> 24];
const branch = base.add(layout.catalog);
// Let agy construct the native Orchestrator model entries.
Memory.patchCode(branch, 5, code => {
  const writer = new X86Writer(code, {pc: branch});
  writer.putJmpAddress(base.add(layout.catalog_target));
  writer.flush();
});
// Stored Orchestrator/worker IDs need existing metadata when rebuilding slash commands.
const lookup = base.add(layout.lookup);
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
// Only child contexts with a valid native planner/executor pair gain phase tools.
const preconditions = base.add(layout.preconditions);
const childCheck = Memory.alloc(Process.pageSize, {near: preconditions, maxDistance: 0x7fffffff});
Memory.patchCode(childCheck, 128, code => {
  const writer = new X86Writer(code, {pc: childCheck});
  writer.putBytes([0x48, 0x83, 0xbb, ...displacement(layout.child_offset), 0]);
  writer.putJccShortLabel('je', 'valid', 'no-hint');
  writer.putBytes([0x48, 0x85, 0xc0]);
  writer.putJccShortLabel('je', 'disabled', 'no-hint');
  writer.putBytes([0x48, 0x8b, 0x50, 8, 0x48, 0x85, 0xd2]);
  writer.putJccShortLabel('je', 'disabled', 'no-hint');
  writer.putBytes([0x48, 0x8b, 0x92, ...displacement(layout.plan_offset), 0x48, 0x85, 0xd2]);
  writer.putJccShortLabel('je', 'disabled', 'no-hint');
  writer.putBytes([0x48, 0x8b, 0x52, 8, 0x48, 0x85, 0xd2]);
  writer.putJccShortLabel('je', 'disabled', 'no-hint');
  writer.putBytes([0x83, 0x3a, 0]);
  writer.putJccShortLabel('je', 'disabled', 'no-hint');
  writer.putLabel('valid');
  writer.putJmpAddress(base.add(layout.child_valid));
  writer.putLabel('disabled');
  writer.putJmpAddress(base.add(layout.child_disabled));
  writer.flush();
});
Memory.patchCode(preconditions, 10, code => {
  const writer = new X86Writer(code, {pc: preconditions});
  writer.putJmpAddress(childCheck);
  writer.putNopPadding(5);
  writer.flush();
});

// Keep native phase handoffs from being overwritten by the subagent's spawn model.
const adjust = base.add(layout.adjust);
const adjusted = Memory.alloc(Process.pageSize, {near: adjust, maxDistance: 0x7fffffff});
Memory.patchCode(adjusted, 128, code => {
  const writer = new X86Writer(code, {pc: adjusted});
  writer.putBytes([0x48, 0x8b, 0x50, 8, 0x48, 0x85, 0xd2]);
  writer.putJccShortLabel('je', 'original', 'no-hint');
  writer.putBytes([0x48, 0x8b, 0x92, ...displacement(layout.plan_offset), 0x48, 0x85, 0xd2]);
  writer.putJccShortLabel('je', 'original', 'no-hint');
  writer.putBytes([0x48, 0x8b, 0x52, 8, 0x48, 0x85, 0xd2]);
  writer.putJccShortLabel('je', 'original', 'no-hint');
  writer.putBytes([0x83, 0x3a, 0]);
  writer.putJccShortLabel('je', 'original', 'no-hint');
  writer.putBytes([0x48, 0x89, 0x44, 0x24, 0x38]); // Keep the original Go stack root initialized.
  writer.putJmpAddress(base.add(layout.adjust_target));
  writer.putLabel('original');
  const relocator = new X86Relocator(adjust, writer);
  let size = 0;
  while (size < 5) size = relocator.readOne();
  relocator.writeAll();
  writer.putJmpAddress(adjust.add(size));
  writer.flush();
});
Memory.patchCode(adjust, 5, code => {
  const writer = new X86Writer(code, {pc: adjust});
  writer.putJmpAddress(adjusted);
  writer.flush();
});

// Inherit the planner/executor pair even if the parent is currently executing.
const resolve = base.add(layout.resolve);
const resolved = Memory.alloc(Process.pageSize, {near: resolve, maxDistance: 0x7fffffff});
Memory.patchCode(resolved, 128, code => {
  const writer = new X86Writer(code, {pc: resolved});
  writer.putBytes([0x48, 0x8b, 0x94, 0x24, 8, 1, 0, 0, 0x48, 0x85, 0xd2]);
  writer.putJccShortLabel('je', 'original', 'no-hint');
  writer.putBytes([0x48, 0x8b, 0x52, 8, 0x48, 0x85, 0xd2]);
  writer.putJccShortLabel('je', 'original', 'no-hint');
  writer.putBytes([0x48, 0x83, 0xba, ...displacement(layout.plan_offset), 0]);
  writer.putJccShortLabel('je', 'original', 'no-hint');
  writer.putBytes([0xb8, 0xbb, 5, 0, 0]); // The launcher's native planner alias (1467).
  writer.putLabel('original');
  const relocator = new X86Relocator(resolve, writer);
  relocator.readOne();
  relocator.writeAll();
  writer.putJmpAddress(resolve.add(8));
  writer.flush();
});
Memory.patchCode(resolve, 8, code => {
  const writer = new X86Writer(code, {pc: resolve});
  writer.putJmpAddress(resolved);
  writer.putNopPadding(3);
  writer.flush();
});
send({ready: true});
