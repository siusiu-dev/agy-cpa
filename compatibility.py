"""Resolve validated Windows x64 Go hook sites across compatible agy builds."""
import mmap
import re
import struct

PREFIX = 'google3/third_party/'
FUNCTIONS = {
    'catalog': PREFIX + 'jetski/language_server/code_assist_client/codeassistclient.(*CodeAssistClient).fetchAvailableModels',
    'synthesize': PREFIX + 'jetski/language_server/code_assist_client/codeassistclient.synthesizeOrchestratorModels',
    'lookup': PREFIX + 'jetski/models/model_config/model_config.GetModelInfoFromKeyWithContext',
    'preconditions': PREFIX + 'jetski/cortex/core/planexecute/planexecute.checkPreconditions',
    'adjust': PREFIX + 'jetski/cortex/config/config.AdjustDeclarativeSubagent',
    'resolve': PREFIX + 'oneharness/internal/tools/tools.subagentResolver.resolveModel',
    'planner_field': PREFIX + 'jetski/cortex_pb/cortex_go_proto.(*CascadeConfig).GetPlannerConfig',
    'plan_field': PREFIX + 'jetski/cortex_pb/cortex_go_proto.(*CascadePlannerConfig).GetPlanExecuteConfig',
    'execution_field': PREFIX + 'jetski/cortex_pb/cortex_go_proto.(*PlanExecuteConfig).GetExecutionModel',
    'model_field': PREFIX + 'jetski/cortex_pb/cortex_go_proto.(*SubagentSpec).GetModel',
}


def inspect_binary(path):
    """Fail before spawning when any required symbol, ABI or code shape is unknown."""
    try:
        with path.open('rb') as file, mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as data:
            return _inspect(data)
    except (ValueError, IndexError, KeyError, struct.error, OverflowError) as error:
        raise ValueError(f'Unsupported agy binary: {error}') from error


def _inspect(data):
    def require(condition, message):
        if not condition:
            raise ValueError(message)

    def unpack(fmt, offset):
        return struct.unpack_from(fmt, data, offset)

    require(data[:2] == b'MZ', 'missing PE header')
    pe, = unpack('<I', 0x3c)
    require(data[pe:pe + 4] == b'PE\0\0', 'missing PE signature')
    machine, count = unpack('<HH', pe + 4)
    optional_size, = unpack('<H', pe + 20)
    require(machine == 0x8664 and unpack('<H', pe + 24)[0] == 0x20b, 'expected Windows x64')
    require(0 < count <= 96 and optional_size >= 64, 'invalid PE sections')
    sections = []
    for index in range(count):
        offset = pe + 24 + optional_size + index * 40
        name = data[offset:offset + 8].rstrip(b'\0')
        _, rva, raw_size, raw = unpack('<IIII', offset + 8)
        require(raw + raw_size <= len(data), 'truncated PE section')
        sections.append((name, rva, raw, raw_size))
    text = [section for section in sections if section[0] == b'.text']
    rdata = [section for section in sections if section[0] == b'.rdata']
    require(len(text) == len(rdata) == 1, 'missing or duplicate Go executable sections')
    text, rdata = text[0], rdata[0]

    def file_offset(rva):
        for _, start, raw, size in sections:
            if start <= rva < start + size:
                return raw + rva - start
        raise ValueError('address outside executable sections')

    headers = []
    pos = rdata[2]
    while True:
        pos = data.find(bytes.fromhex('f1ffffff00000108'), pos, rdata[2] + rdata[3])
        if pos < 0:
            break
        fields = unpack('<8Q', pos + 8)
        nfunc, nfiles, text_start, names, cu, files, pctab, pcln = fields
        if (0 < nfunc < 1000000 and 0 < nfiles < 1000000 and
                72 <= names < cu <= files <= pctab < pcln and
                pos + pcln + (nfunc + 1) * 8 <= rdata[2] + rdata[3]):
            headers.append((pos, fields))
        pos += 8
    require(len(headers) == 1, 'missing or ambiguous Go function table')
    header, (nfunc, _, text_start, names, cu, _, _, pcln) = headers[0]
    require(text_start == 0, 'unknown Go text addressing')
    requested = {}
    for key, name in FUNCTIONS.items():
        needle = name.encode() + b'\0'
        offset = data.find(needle, header + names, header + cu)
        require(offset >= 0, f'missing Go symbol {name}')
        require(data.find(needle, offset + 1, header + cu) < 0, f'ambiguous Go symbol {name}')
        requested[offset - header - names] = key
    functions = {}
    for index in range(nfunc):
        entry, metadata = unpack('<II', header + pcln + index * 8)
        name_offset, = unpack('<i', header + pcln + metadata + 4)
        if name_offset in requested:
            end, = unpack('<I', header + pcln + (index + 1) * 8)
            require(0 <= entry < end <= text[3], 'function outside code section')
            rva = text[1] + entry
            key = requested[name_offset]
            require(key not in functions, f'duplicate function {key}')
            functions[key] = (rva, bytes(data[file_offset(rva):file_offset(rva) + end - entry]))
    require(len(functions) == len(FUNCTIONS), 'incomplete Go function table')

    def unique(key, pattern):
        matches = list(re.finditer(pattern, functions[key][1], re.DOTALL))
        require(len(matches) == 1, f'changed or ambiguous {key} instructions')
        return matches[0]

    def exact(key, expected):
        require(functions[key][1].startswith(bytes.fromhex(expected)), f'changed {key} field layout')

    exact('planner_field', '4885c07405488b4008c331c0c3')
    field = unique('plan_field', rb'\x48\x85\xc0\x74\x08\x48\x8b\x80(.{4})\xc3\x31\xc0\xc3')
    plan_offset, = struct.unpack('<I', field[1])
    require(0 < plan_offset < 4096 and plan_offset % 8 == 0, 'invalid PlanExecuteConfig field')
    exact('execution_field', '4885c0740c488b48084885c974038b01c331c0c3')
    exact('model_field', '4885c074048b4048c331c0c3')
    for model in (1667, 1669):
        require(b'\x81\xf9' + struct.pack('<I', model) in functions['synthesize'][1],
                'changed native Orchestrator model IDs')

    layout = {'plan_offset': plan_offset, 'patches': [],
              'guards': [{'rva': rva, 'expected': code.hex()} for rva, code in functions.values()]}

    def patch(key, rva, size):
        offset = file_offset(rva)
        layout[key] = rva
        layout['patches'].append({'rva': rva, 'file_offset': offset,
                                  'expected': data[offset:offset + size].hex()})

    code_rva, code = functions['catalog']
    try:
        catalog = unique('catalog', rb'\x48\x8b\x54\x24.\x48\x83\xfa\x1c\x74\x04\x31\xc9\xeb')
        calls = []
        for match in re.finditer(rb'\xe8(.{4})(?:\x48\x8b\x54\x24.)?\x89\xc1\x48\x8b\x44\x24.\xeb\x02\x31\xc9', code, re.DOTALL):
            target = code_rva + match.start() + 5 + struct.unpack('<i', match[1])[0]
            if target == functions['synthesize'][0]:
                calls.append(code_rva + match.start())
        require(len(calls) == 1 and code_rva + catalog.start() < calls[0], 'changed catalog synthesis call')
        patch('catalog', code_rva + catalog.start(), 5)
        layout['catalog_target'] = calls[0]
    except ValueError:
        branch = unique('catalog', rb'\x48\x83\xfb\x1c\x74\x04\x31\xc9\xeb.')
        decorate = unique('catalog', rb'\x90\x84\xc9\x74\x07(\xb9\x01\x00\x00\x00\xeb.)')
        dest = decorate.end() + struct.unpack('<b', decorate.group(1)[-1:])[0]
        require(code_rva + branch.start() < code_rva + decorate.start() + 5, 'changed catalog decorate order')
        require(0 <= dest <= len(code) - 7 and code[dest:dest + 7] == bytes.fromhex('884c243684c974'),
                'changed catalog decorate branch')
        patch('catalog', code_rva + branch.start(), 5)
        layout['catalog_target'] = code_rva + decorate.start() + 5
    require(re.match(rb'\x49\x3b\x66\x10\x0f\x86....', functions['lookup'][1], re.DOTALL),
            'changed model lookup ABI')
    patch('lookup', functions['lookup'][0], 10)

    child = unique('preconditions', rb'\x48\x85\xdb\x74\x12\x48\x83\xbb(.{4})\x00\x74\x08'
                   rb'\x31\xc0\x31\xdb\x31\xc9\xc9\xc3\x48\x85\xc0\x74\x06\x48\x8b\x50\x08')
    layout['child_offset'], = struct.unpack('<I', child[1])
    require(0 < layout['child_offset'] < 4096 and layout['child_offset'] % 8 == 0, 'invalid child context field')
    require(b'\x48\x8b\x92' + struct.pack('<I', plan_offset) +
            bytes.fromhex('eb0231d24885d2740d488b52084885d274048b12') in functions['preconditions'][1],
            'changed phase preconditions ABI')
    patch('preconditions', functions['preconditions'][0] + child.start() + 5, 10)
    layout['child_disabled'] = layout['preconditions'] + 10
    layout['child_valid'] = layout['preconditions'] + 18

    require(re.match(re.escape(bytes.fromhex('493b66100f86')) + b'....' +
                     re.escape(bytes.fromhex('554889e54883ec284885c0')), functions['adjust'][1], re.DOTALL),
            'changed subagent adjustment ABI')
    adjust = unique('adjust', re.escape(bytes.fromhex('4885db74058b5348eb0231d2488944243885d20f84')) + rb'(.{4})')
    patch('adjust', functions['adjust'][0] + adjust.start(), 5)
    layout['adjust_target'] = functions['adjust'][0] + adjust.end() + struct.unpack('<i', adjust[1])[0]
    require(data[file_offset(layout['adjust_target']):file_offset(layout['adjust_target']) + 7] ==
            bytes.fromhex('488b50084885d2'), 'changed subagent adjustment continuation')

    require(re.match(re.escape(bytes.fromhex('4c8d6424804d3b66100f86')) + b'....' +
                     re.escape(bytes.fromhex('554889e54881ecf80000004889842408010000')), functions['resolve'][1], re.DOTALL),
            'changed model inheritance ABI')
    resolve = unique('resolve', re.escape(bytes.fromhex('488b9c24f0000000488d0d')) + rb'(.{4})' +
                     re.escape(bytes.fromhex('bf0700000031f64531c0c9c3')))
    patch('resolve', functions['resolve'][0] + resolve.start(), 8)
    inherit_string = layout['resolve'] + 15 + struct.unpack('<i', resolve[1])[0]
    require(data[file_offset(inherit_string):file_offset(inherit_string) + 7] == b'inherit',
            'changed model inheritance return')
    return layout
