use memmap2::Mmap;
use std::fs::File;
use std::path::Path;

const PREFIX: &str = "google3/third_party/";

#[derive(Clone, Debug)]
pub struct PatchSite {
    pub rva: u32,
    pub file_offset: usize,
    pub expected: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct GuardSite {
    pub rva: u32,
    pub expected: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct BinaryLayout {
    pub plan_offset: u32,
    pub child_offset: u32,
    pub catalog: u32,
    pub catalog_target: u32,
    pub lookup: u32,
    pub preconditions: u32,
    pub child_disabled: u32,
    pub child_valid: u32,
    pub adjust: u32,
    pub adjust_target: u32,
    pub resolve: u32,
    pub patches: Vec<PatchSite>,
    pub guards: Vec<GuardSite>,
}

#[inline]
fn u16_le(data: &[u8], off: usize) -> Result<u16, String> {
    let b = data.get(off..off + 2).ok_or_else(|| "unexpected EOF reading u16".to_string())?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

#[inline]
fn u32_le(data: &[u8], off: usize) -> Result<u32, String> {
    let b = data.get(off..off + 4).ok_or_else(|| "unexpected EOF reading u32".to_string())?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[inline]
fn i32_le(data: &[u8], off: usize) -> Result<i32, String> {
    let b = data.get(off..off + 4).ok_or_else(|| "unexpected EOF reading i32".to_string())?;
    Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[inline]
fn u64_le(data: &[u8], off: usize) -> Result<u64, String> {
    let b = data.get(off..off + 8).ok_or_else(|| "unexpected EOF reading u64".to_string())?;
    Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

fn find_bytes(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() || start > haystack.len() || haystack.len() - start < needle.len() {
        return None;
    }
    haystack[start..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| start + p)
}

fn find_all_bytes(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    if needle.is_empty() || haystack.len() < needle.len() {
        return out;
    }
    let mut pos = 0;
    while let Some(idx) = find_bytes(haystack, needle, pos) {
        out.push(idx);
        pos = idx + 1;
    }
    out
}

pub fn inspect_binary(path: &Path) -> Result<BinaryLayout, String> {
    let file = File::open(path).map_err(|e| format!("Unsupported agy binary: {e}"))?;
    let mmap = unsafe { Mmap::map(&file) }.map_err(|e| format!("Unsupported agy binary: {e}"))?;
    inspect_bytes(&mmap).map_err(|e| format!("Unsupported agy binary: {e}"))
}

pub fn inspect_bytes(data: &[u8]) -> Result<BinaryLayout, String> {
    if data.len() < 0x40 || &data[0..2] != b"MZ" {
        return Err("missing PE header".into());
    }
    let pe = u32_le(data, 0x3c)? as usize;
    if data.get(pe..pe + 4) != Some(b"PE\0\0") {
        return Err("missing PE signature".into());
    }
    let machine = u16_le(data, pe + 4)?;
    let count = u16_le(data, pe + 6)? as usize;
    let opt_size = u16_le(data, pe + 20)? as usize;
    let magic = u16_le(data, pe + 24)?;
    if machine != 0x8664 || magic != 0x20b {
        return Err("expected Windows x64".into());
    }
    if count == 0 || count > 96 || opt_size < 64 {
        return Err("invalid PE sections".into());
    }

    #[derive(Clone, Copy)]
    struct Sec {
        name: [u8; 8],
        rva: u32,
        raw: usize,
        raw_size: usize,
    }
    let mut sections = Vec::with_capacity(count);
    for idx in 0..count {
        let off = pe + 24 + opt_size + idx * 40;
        let name_slice = data.get(off..off + 8).ok_or_else(|| "truncated section header".to_string())?;
        let mut name = [0u8; 8];
        name.copy_from_slice(name_slice);
        let rva = u32_le(data, off + 12)?;
        let raw_size = u32_le(data, off + 16)? as usize;
        let raw = u32_le(data, off + 20)? as usize;
        if raw.saturating_add(raw_size) > data.len() {
            return Err("truncated PE section".into());
        }
        sections.push(Sec { name, rva, raw, raw_size });
    }

    let text_secs: Vec<_> = sections.iter().filter(|s| &s.name[..5] == b".text" && s.name[5..].iter().all(|&b| b == 0)).copied().collect();
    let rdata_secs: Vec<_> = sections.iter().filter(|s| &s.name[..6] == b".rdata" && s.name[6..].iter().all(|&b| b == 0)).copied().collect();
    if text_secs.len() != 1 || rdata_secs.len() != 1 {
        return Err("missing or duplicate Go executable sections".into());
    }
    let text = text_secs[0];
    let rdata = rdata_secs[0];

    let file_offset = |rva: u32| -> Result<usize, String> {
        for s in &sections {
            let end = s.rva as u64 + s.raw_size as u64;
            if (rva as u64) >= (s.rva as u64) && (rva as u64) < end {
                return Ok(s.raw + (rva - s.rva) as usize);
            }
        }
        Err("address outside executable sections".into())
    };

    let rdata_end = rdata.raw + rdata.raw_size;
    let rdata_slice = &data[..rdata_end];
    let pcln_magic = [0xf1, 0xff, 0xff, 0xff, 0x00, 0x00, 0x01, 0x08];
    let mut headers = Vec::new();
    let mut pos = rdata.raw;
    while let Some(found) = find_bytes(rdata_slice, &pcln_magic, pos) {
        if found + 72 <= rdata_end {
            let nfunc = u64_le(data, found + 8)?;
            let nfiles = u64_le(data, found + 16)?;
            let text_start = u64_le(data, found + 24)?;
            let names = u64_le(data, found + 32)?;
            let cu = u64_le(data, found + 40)?;
            let files = u64_le(data, found + 48)?;
            let pctab = u64_le(data, found + 56)?;
            let pcln = u64_le(data, found + 64)?;
            if nfunc > 0
                && nfunc < 1_000_000
                && nfiles > 0
                && nfiles < 1_000_000
                && 72 <= names
                && names < cu
                && cu <= files
                && files <= pctab
                && pctab < pcln
                && (found as u64) + pcln + (nfunc + 1) * 8 <= rdata_end as u64
            {
                headers.push((found, nfunc as usize, text_start, names as usize, cu as usize, pcln as usize));
            }
        }
        pos = found + 8;
    }
    if headers.len() != 1 {
        return Err("missing or ambiguous Go function table".into());
    }
    let (header, nfunc, text_start, names, cu, pcln) = headers[0];
    if text_start != 0 {
        return Err("unknown Go text addressing".into());
    }

    let specs: [(&str, &[&str]); 10] = [
        (
            "catalog",
            &[
                "jetski/language_server/code_assist_client/codeassistclient.(*CodeAssistClient).fetchAvailableModels",
                "jetski/language_server/code_assist_client/codeassistclient.(*CodeAssistClient).fetchAvailableModelsEntry",
            ],
        ),
        ("synthesize", &["jetski/language_server/code_assist_client/codeassistclient.synthesizeOrchestratorModels"]),
        (
            "lookup",
            &[
                "jetski/models/model_config/model_config.GetModelInfoFromKeyWithContext",
                "oneharness/internal/modelcatalog/modelcatalog.GetModelInfoFromKeyWithContext",
            ],
        ),
        ("preconditions", &["jetski/cortex/core/planexecute/planexecute.checkPreconditions"]),
        ("adjust", &["jetski/cortex/config/config.AdjustDeclarativeSubagent"]),
        ("resolve", &["oneharness/internal/tools/tools.subagentResolver.resolveModel"]),
        ("planner_field", &["jetski/cortex_pb/cortex_go_proto.(*CascadeConfig).GetPlannerConfig"]),
        ("plan_field", &["jetski/cortex_pb/cortex_go_proto.(*CascadePlannerConfig).GetPlanExecuteConfig"]),
        ("execution_field", &["jetski/cortex_pb/cortex_go_proto.(*PlanExecuteConfig).GetExecutionModel"]),
        ("model_field", &["jetski/cortex_pb/cortex_go_proto.(*SubagentSpec).GetModel"]),
    ];

    let names_slice = &data[..header + cu];
    let mut requested: Vec<(usize, &str)> = Vec::new();
    for (key, cands) in &specs {
        let mut matched_any = false;
        for cand in *cands {
            let mut needle = Vec::with_capacity(PREFIX.len() + cand.len() + 1);
            needle.extend_from_slice(PREFIX.as_bytes());
            needle.extend_from_slice(cand.as_bytes());
            needle.push(0);
            if let Some(off) = find_bytes(names_slice, &needle, header + names) {
                if find_bytes(names_slice, &needle, off + 1).is_some() {
                    return Err(format!("ambiguous Go symbol {PREFIX}{cand}"));
                }
                requested.push((off - header - names, *key));
                matched_any = true;
            }
        }
        if !matched_any {
            return Err(format!("missing Go symbol {PREFIX}{}", cands[0]));
        }
    }

    let mut functions: std::collections::HashMap<&str, (u32, Vec<u8>)> = std::collections::HashMap::new();
    for idx in 0..nfunc {
        let entry = u32_le(data, header + pcln + idx * 8)?;
        let metadata = u32_le(data, header + pcln + idx * 8 + 4)? as usize;
        let name_offset = i32_le(data, header + pcln + metadata + 4)?;
        if name_offset >= 0 {
            let no = name_offset as usize;
            if let Some((_, key)) = requested.iter().find(|&&(req_no, _)| req_no == no) {
                let end = u32_le(data, header + pcln + (idx + 1) * 8)?;
                if entry >= end || (end as usize) > text.raw_size {
                    return Err("function outside code section".into());
                }
                let rva = text.rva + entry;
                let fo = file_offset(rva)?;
                let code = data[fo..fo + (end - entry) as usize].to_vec();
                if functions.insert(key, (rva, code)).is_some() {
                    return Err(format!("duplicate function {key}"));
                }
            }
        }
    }
    if functions.len() != specs.len() {
        return Err("incomplete Go function table".into());
    }

    let get_fn = |k: &str| -> (u32, &[u8]) {
        let (rva, ref v) = functions[k];
        (rva, v.as_slice())
    };

    if !get_fn("planner_field").1.starts_with(&[0x48, 0x85, 0xc0, 0x74, 0x05, 0x48, 0x8b, 0x40, 0x08, 0xc3, 0x31, 0xc0, 0xc3]) {
        return Err("changed planner_field field layout".into());
    }
    let plan_code = get_fn("plan_field").1;
    let plan_matches: Vec<usize> = find_all_bytes(plan_code, &[0x48, 0x85, 0xc0, 0x74, 0x08, 0x48, 0x8b, 0x80])
        .into_iter()
        .filter(|&i| plan_code.get(i + 12..i + 17) == Some(&[0xc3, 0x31, 0xc0, 0xc3]))
        .collect();
    // Wait: [0x48,0x85,0xc0,0x74,0x08,0x48,0x8b,0x80] is 8 bytes + 4 bytes offset = 12, then c3 31 c0 c3 is 4 bytes (12..16)!
    let plan_matches: Vec<usize> = if plan_matches.is_empty() {
        find_all_bytes(plan_code, &[0x48, 0x85, 0xc0, 0x74, 0x08, 0x48, 0x8b, 0x80])
            .into_iter()
            .filter(|&i| plan_code.get(i + 12..i + 16) == Some(&[0xc3, 0x31, 0xc0, 0xc3]))
            .collect()
    } else {
        plan_matches
    };
    if plan_matches.len() != 1 {
        return Err("changed or ambiguous plan_field instructions".into());
    }
    let plan_offset = u32_le(plan_code, plan_matches[0] + 8)?;
    if plan_offset == 0 || plan_offset >= 4096 || plan_offset % 8 != 0 {
        return Err("invalid PlanExecuteConfig field".into());
    }
    if !get_fn("execution_field").1.starts_with(&[0x48, 0x85, 0xc0, 0x74, 0x0c, 0x48, 0x8b, 0x48, 0x08, 0x48, 0x85, 0xc9, 0x74, 0x03, 0x8b, 0x01, 0xc3, 0x31, 0xc0, 0xc3]) {
        return Err("changed execution_field field layout".into());
    }
    if !get_fn("model_field").1.starts_with(&[0x48, 0x85, 0xc0, 0x74, 0x04, 0x8b, 0x40, 0x48, 0xc3, 0x31, 0xc0, 0xc3]) {
        return Err("changed model_field field layout".into());
    }

    let (synth_rva, synth_code) = get_fn("synthesize");
    for m in [1667u32, 1669u32] {
        let mut pat = vec![0x81, 0xf9];
        pat.extend_from_slice(&m.to_le_bytes());
        if find_bytes(synth_code, &pat, 0).is_none() {
            return Err("changed native Orchestrator model IDs".into());
        }
    }

    let guards: Vec<GuardSite> = functions
        .values()
        .map(|(rva, code)| GuardSite { rva: *rva, expected: code.clone() })
        .collect();
    let mut patches = Vec::new();
    let mut make_patch = |rva: u32, size: usize| -> Result<u32, String> {
        let fo = file_offset(rva)?;
        let expected = data.get(fo..fo + size).ok_or_else(|| "truncated patch site".to_string())?.to_vec();
        patches.push(PatchSite { rva, file_offset: fo, expected });
        Ok(rva)
    };

    // 1. catalog
    let (cat_rva, cat_code) = get_fn("catalog");
    let mut catalog_site = None;
    let mut catalog_target = None;

    // Legacy pattern
    let leg_matches: Vec<usize> = find_all_bytes(cat_code, &[0x48, 0x8b, 0x54, 0x24])
        .into_iter()
        .filter(|&i| cat_code.get(i + 5..i + 14) == Some(&[0x48, 0x83, 0xfa, 0x1c, 0x74, 0x04, 0x31, 0xc9, 0xeb]))
        .collect();
    if leg_matches.len() == 1 {
        let mut calls = Vec::new();
        for (i, w) in cat_code.windows(16).enumerate() {
            if w[0] == 0xe8 {
                let disp = i32_le(cat_code, i + 1)?;
                let target = (cat_rva as i64 + i as i64 + 5 + disp as i64) as u32;
                if target == synth_rva {
                    let rest = &cat_code[i + 5..];
                    let has_tail = rest.starts_with(&[0x89, 0xc1, 0x48, 0x8b, 0x44, 0x24])
                        && rest.get(7..11) == Some(&[0xeb, 0x02, 0x31, 0xc9])
                        || (rest.starts_with(&[0x48, 0x8b, 0x54, 0x24])
                            && rest.get(5..11) == Some(&[0x89, 0xc1, 0x48, 0x8b, 0x44, 0x24])
                            && rest.get(12..16) == Some(&[0xeb, 0x02, 0x31, 0xc9]));
                    if has_tail {
                        calls.push(cat_rva + i as u32);
                    }
                }
            }
        }
        if calls.len() == 1 && cat_rva + (leg_matches[0] as u32) < calls[0] {
            catalog_site = Some(make_patch(cat_rva + leg_matches[0] as u32, 5)?);
            catalog_target = Some(calls[0]);
        }
    }
    if catalog_site.is_none() {
        let branch_matches: Vec<usize> = find_all_bytes(cat_code, &[0x48, 0x83, 0xfb, 0x1c, 0x74, 0x04, 0x31, 0xc9, 0xeb])
            .into_iter()
            .filter(|&i| i + 10 <= cat_code.len())
            .collect();
        if branch_matches.len() != 1 {
            return Err("changed or ambiguous catalog instructions".into());
        }
        let branch_off = branch_matches[0];
        let dec_needle = [0x84, 0xc9, 0x74, 0x07, 0xb9, 0x01, 0x00, 0x00, 0x00, 0xeb];
        let dec_matches: Vec<usize> = find_all_bytes(cat_code, &dec_needle)
            .into_iter()
            .filter(|&i| i + 11 <= cat_code.len())
            .collect();
        if dec_matches.is_empty() || dec_matches.len() > 2 {
            return Err("changed or ambiguous catalog decorate instructions".into());
        }
        let dec_off = dec_matches[0];
        let jmp_disp = cat_code[dec_off + 10] as i8 as isize;
        let dest = (dec_off + 11) as isize + jmp_disp;
        if !(cat_rva + (branch_off as u32) < cat_rva + (dec_off as u32) + 4) {
            return Err("changed catalog decorate order".into());
        }
        if dest < 0 || (dest as usize) + 7 > cat_code.len() {
            return Err("changed catalog decorate branch".into());
        }
        let d = dest as usize;
        if cat_code[d..d + 3] != [0x88, 0x4c, 0x24]
            || (cat_code[d + 3] != 0x35 && cat_code[d + 3] != 0x36)
            || cat_code[d + 4..d + 7] != [0x84, 0xc9, 0x74]
        {
            return Err("changed catalog decorate branch".into());
        }
        catalog_site = Some(make_patch(cat_rva + branch_off as u32, 5)?);
        catalog_target = Some(cat_rva + dec_off as u32 + 4);
    }

    // 2. lookup
    let (lookup_rva, lookup_code) = get_fn("lookup");
    if lookup_code.len() < 10 || &lookup_code[0..6] != &[0x49, 0x3b, 0x66, 0x10, 0x0f, 0x86] {
        return Err("changed model lookup ABI".into());
    }
    let lookup = make_patch(lookup_rva, 10)?;

    // 3. preconditions
    let (pre_rva, pre_code) = get_fn("preconditions");
    let child_matches: Vec<usize> = find_all_bytes(pre_code, &[0x48, 0x85, 0xdb, 0x74, 0x12, 0x48, 0x83, 0xbb])
        .into_iter()
        .filter(|&i| {
            pre_code.get(i + 12..i + 29)
                == Some(&[
                    0x00, 0x74, 0x08, 0x31, 0xc0, 0x31, 0xdb, 0x31, 0xc9, 0xc9, 0xc3, 0x48, 0x85, 0xc0, 0x74, 0x06,
                    0x48, 0x8b, 0x50, 0x08,
                ][..17])
        })
        .collect();
    // Wait: let's check exact tail length: i+12 .. i+32 (20 bytes)! Let's write cleanly:
    let tail_expected: [u8; 20] = [
        0x00, 0x74, 0x08, 0x31, 0xc0, 0x31, 0xdb, 0x31, 0xc9, 0xc9, 0xc3, 0x48, 0x85, 0xc0, 0x74, 0x06, 0x48, 0x8b,
        0x50, 0x08,
    ];
    let child_matches: Vec<usize> = if child_matches.is_empty() {
        find_all_bytes(pre_code, &[0x48, 0x85, 0xdb, 0x74, 0x12, 0x48, 0x83, 0xbb])
            .into_iter()
            .filter(|&i| pre_code.get(i + 12..i + 32) == Some(&tail_expected[..]))
            .collect()
    } else {
        child_matches
    };
    if child_matches.len() != 1 {
        return Err("changed or ambiguous preconditions instructions".into());
    }
    let child_off = child_matches[0];
    let child_offset = u32_le(pre_code, child_off + 8)?;
    if child_offset == 0 || child_offset >= 4096 || child_offset % 8 != 0 {
        return Err("invalid child context field".into());
    }
    let mut plan_pat = vec![0x48, 0x8b, 0x92];
    plan_pat.extend_from_slice(&plan_offset.to_le_bytes());
    plan_pat.extend_from_slice(&[0xeb, 0x02, 0x31, 0xd2, 0x48, 0x85, 0xd2, 0x74, 0x0d, 0x48, 0x8b, 0x52, 0x08, 0x48, 0x85, 0xd2, 0x74, 0x04, 0x8b, 0x12]);
    if find_bytes(pre_code, &plan_pat, 0).is_none() {
        return Err("changed phase preconditions ABI".into());
    }
    let preconditions = make_patch(pre_rva + child_off as u32 + 5, 10)?;
    let child_disabled = preconditions + 10;
    let child_valid = preconditions + 18;

    // 4. adjust
    let (adj_rva, adj_code) = get_fn("adjust");
    if adj_code.len() < 20
        || &adj_code[0..6] != &[0x49, 0x3b, 0x66, 0x10, 0x0f, 0x86]
        || &adj_code[10..20] != &[0x55, 0x48, 0x89, 0xe5, 0x48, 0x83, 0xec, 0x28, 0x48, 0x85, 0xc0][..10]
    {
        return Err("changed subagent adjustment ABI".into());
    }
    if adj_code.get(10..21) != Some(&[0x55, 0x48, 0x89, 0xe5, 0x48, 0x83, 0xec, 0x28, 0x48, 0x85, 0xc0][..]) {
        return Err("changed subagent adjustment ABI".into());
    }
    let adj_needle: [u8; 21] = [
        0x48, 0x85, 0xdb, 0x74, 0x05, 0x8b, 0x53, 0x48, 0xeb, 0x02, 0x31, 0xd2, 0x48, 0x89, 0x44, 0x24, 0x38, 0x85,
        0xd2, 0x0f, 0x84,
    ];
    let adj_matches: Vec<usize> = find_all_bytes(adj_code, &adj_needle)
        .into_iter()
        .filter(|&i| i + 25 <= adj_code.len())
        .collect();
    if adj_matches.len() != 1 {
        return Err("changed or ambiguous adjust instructions".into());
    }
    let adj_off = adj_matches[0];
    let adjust = make_patch(adj_rva + adj_off as u32, 5)?;
    let adj_disp = i32_le(adj_code, adj_off + 21)?;
    let adjust_target = (adj_rva as i64 + (adj_off + 25) as i64 + adj_disp as i64) as u32;
    let adj_tgt_fo = file_offset(adjust_target)?;
    if data.get(adj_tgt_fo..adj_tgt_fo + 7) != Some(&[0x48, 0x8b, 0x50, 0x08, 0x48, 0x85, 0xd2][..]) {
        return Err("changed subagent adjustment continuation".into());
    }

    // 5. resolve
    let (res_rva, res_code) = get_fn("resolve");
    if res_code.len() < 31
        || &res_code[0..7] != &[0x4c, 0x8d, 0x64, 0x24, 0x80, 0x4d, 0x3b]
        || &res_code[7..10] != &[0x66, 0x10, 0x0f]
        || res_code[10] != 0x86
        || &res_code[15..31] != &[0x55, 0x48, 0x89, 0xe5, 0x48, 0x81, 0xec, 0xf8, 0x00, 0x00, 0x00, 0x48, 0x89, 0x84, 0x24, 0x08][..16]
    {
        return Err("changed model inheritance ABI".into());
    }
    if res_code.get(15..33) != Some(&[0x55, 0x48, 0x89, 0xe5, 0x48, 0x81, 0xec, 0xf8, 0x00, 0x00, 0x00, 0x48, 0x89, 0x84, 0x24, 0x08, 0x01, 0x00, 0x00][..18]) {
        // check full 19 bytes (15..34)
    }
    if res_code.get(15..34) != Some(&[0x55, 0x48, 0x89, 0xe5, 0x48, 0x81, 0xec, 0xf8, 0x00, 0x00, 0x00, 0x48, 0x89, 0x84, 0x24, 0x08, 0x01, 0x00, 0x00][..]) {
        return Err("changed model inheritance ABI".into());
    }
    let res_head: [u8; 11] = [0x48, 0x8b, 0x9c, 0x24, 0xf0, 0x00, 0x00, 0x00, 0x48, 0x8d, 0x0d];
    let res_tail: [u8; 12] = [0xbf, 0x07, 0x00, 0x00, 0x00, 0x31, 0xf6, 0x45, 0x31, 0xc0, 0xc9, 0xc3];
    let res_matches: Vec<usize> = find_all_bytes(res_code, &res_head)
        .into_iter()
        .filter(|&i| res_code.get(i + 15..i + 27) == Some(&res_tail[..]))
        .collect();
    if res_matches.len() != 1 {
        return Err("changed or ambiguous resolve instructions".into());
    }
    let res_off = res_matches[0];
    let resolve = make_patch(res_rva + res_off as u32, 8)?;
    let res_disp = i32_le(res_code, res_off + 11)?;
    let inherit_rva = (resolve as i64 + 15 + res_disp as i64) as u32;
    let inh_fo = file_offset(inherit_rva)?;
    if data.get(inh_fo..inh_fo + 7) != Some(b"inherit") {
        return Err("changed model inheritance return".into());
    }

    Ok(BinaryLayout {
        plan_offset,
        child_offset,
        catalog: catalog_site.unwrap(),
        catalog_target: catalog_target.unwrap(),
        lookup,
        preconditions,
        child_disabled,
        child_valid,
        adjust,
        adjust_target,
        resolve,
        patches,
        guards,
    })
}
