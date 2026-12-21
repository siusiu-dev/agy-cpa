use crate::compatibility::BinaryLayout;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null;
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows_sys::Win32::System::Diagnostics::Debug::{FlushInstructionCache, ReadProcessMemory, WriteProcessMemory};
use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAllocEx};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, GetExitCodeProcess,
    INFINITE, PROCESS_INFORMATION, ResumeThread, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

#[link(name = "kernel32")]
extern "system" {
    fn CreateProcessW(
        application_name: *const u16,
        command_line: *mut u16,
        process_attributes: *const c_void,
        thread_attributes: *const c_void,
        inherit_handles: i32,
        creation_flags: u32,
        environment: *const c_void,
        current_directory: *const u16,
        startup_info: *const STARTUPINFOW,
        process_information: *mut PROCESS_INFORMATION,
    ) -> i32;
}

#[repr(C)]
struct ProcessBasicInformation {
    reserved1: usize,
    peb_base_address: usize,
    reserved2: [usize; 2],
    unique_process_id: usize,
    reserved3: usize,
}

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationProcess(
        process_handle: HANDLE,
        process_information_class: u32,
        process_information: *mut c_void,
        process_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

static CHILD_HANDLE: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
    if ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT || ctrl_type == CTRL_CLOSE_EVENT {
        INTERRUPTED.store(true, Ordering::SeqCst);
        let h = CHILD_HANDLE.load(Ordering::SeqCst) as HANDLE;
        if !h.is_null() && h != INVALID_HANDLE_VALUE {
            TerminateProcess(h, 130);
        }
        return 0;
    }
    0
}

fn to_wide_null(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn build_command_line(exe: &Path, args: &[String]) -> Vec<u16> {
    fn quote_arg(a: &str) -> String {
        if a.is_empty() || a.bytes().any(|b| b == b' ' || b == b'\t' || b == b'"') {
            let mut out = String::from("\"");
            let mut backslashes = 0usize;
            for ch in a.chars() {
                if ch == '\\' {
                    backslashes += 1;
                } else if ch == '"' {
                    for _ in 0..(backslashes * 2 + 1) {
                        out.push('\\');
                    }
                    out.push('"');
                    backslashes = 0;
                } else {
                    for _ in 0..backslashes {
                        out.push('\\');
                    }
                    backslashes = 0;
                    out.push(ch);
                }
            }
            for _ in 0..(backslashes * 2) {
                out.push('\\');
            }
            out.push('"');
            out
        } else {
            a.to_string()
        }
    }
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(quote_arg(&exe.to_string_lossy()));
    for a in args {
        parts.push(quote_arg(a));
    }
    to_wide_null(&parts.join(" "))
}

fn build_env_block(env: &[(String, String)]) -> Vec<u16> {
    let mut sorted: Vec<(&str, &str)> = env
        .iter()
        .filter(|(k, _)| !k.is_empty() && !k.starts_with('='))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    sorted.sort_by(|a, b| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()));
    let mut block = Vec::new();
    for (k, v) in sorted {
        let entry = format!("{k}={v}");
        block.extend(std::ffi::OsStr::new(&entry).encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

unsafe fn read_remote(process: HANDLE, addr: usize, buf: &mut [u8]) -> Result<(), String> {
    let mut read = 0usize;
    let ok = ReadProcessMemory(process, addr as *const c_void, buf.as_mut_ptr() as *mut c_void, buf.len(), &mut read);
    if ok == 0 || read != buf.len() {
        return Err(format!("ReadProcessMemory failed at {addr:#x}"));
    }
    Ok(())
}

unsafe fn write_remote(process: HANDLE, addr: usize, buf: &[u8]) -> Result<(), String> {
    let mut written = 0usize;
    let ok = WriteProcessMemory(process, addr as *mut c_void, buf.as_ptr() as *const c_void, buf.len(), &mut written);
    if ok == 0 || written != buf.len() {
        return Err(format!("WriteProcessMemory failed at {addr:#x}"));
    }
    Ok(())
}

unsafe fn alloc_near(process: HANDLE, target: usize, size: usize) -> Result<usize, String> {
    const GRANULARITY: usize = 0x10000;
    const MAX_DIST: isize = 0x7000_0000;
    let base_page = target & !(GRANULARITY - 1);
    let mut delta: isize = 0;
    while delta <= MAX_DIST {
        for sign in [1isize, -1isize] {
            if delta == 0 && sign == -1 {
                continue;
            }
            let cand = (base_page as isize).saturating_add(delta * sign);
            if cand <= 0x10000 {
                continue;
            }
            let ptr = VirtualAllocEx(process, cand as *const c_void, size, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
            if !ptr.is_null() {
                let p = ptr as usize;
                let diff = (p as i64) - (target as i64);
                if diff.abs() <= 0x7fff_0000 {
                    return Ok(p);
                }
            }
        }
        delta += GRANULARITY as isize;
    }
    Err(format!("Failed to allocate executable memory near {target:#x}"))
}

fn rel32(from_next: usize, to: usize) -> Result<[u8; 4], String> {
    let diff = (to as i64) - (from_next as i64);
    if diff < i32::MIN as i64 || diff > i32::MAX as i64 {
        return Err(format!("Branch out of rel32 range: {from_next:#x} -> {to:#x}"));
    }
    Ok((diff as i32).to_le_bytes())
}

fn jmp_patch(site_va: usize, target_va: usize, total_len: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(total_len);
    buf.push(0xe9);
    buf.extend_from_slice(&rel32(site_va + 5, target_va)?);
    while buf.len() < total_len {
        buf.push(0x90);
    }
    Ok(buf)
}

pub fn spawn_and_run_patched(
    exe: &Path,
    agy_args: &[String],
    env: &[(String, String)],
    layout: &BinaryLayout,
) -> Result<u32, String> {
    let exe_w = to_wide_null(&exe.to_string_lossy());
    let mut cmd_w = build_command_line(exe, agy_args);
    let env_w = build_env_block(env);

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let ok = unsafe {
        CreateProcessW(
            exe_w.as_ptr(),
            cmd_w.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
            env_w.as_ptr() as *const c_void,
            null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(format!("Failed to spawn {}", exe.display()));
    }

    CHILD_HANDLE.store(pi.hProcess as isize, Ordering::SeqCst);
    unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), 1) };

    let result = (|| -> Result<u32, String> {
        // Read remote PEB -> ImageBaseAddress (offset 0x10 on x64 PEB)
        let mut pbi: ProcessBasicInformation = unsafe { std::mem::zeroed() };
        let mut ret_len = 0u32;
        let status = unsafe {
            NtQueryInformationProcess(
                pi.hProcess,
                0,
                &mut pbi as *mut _ as *mut c_void,
                std::mem::size_of::<ProcessBasicInformation>() as u32,
                &mut ret_len,
            )
        };
        if status != 0 || pbi.peb_base_address == 0 {
            return Err(format!("NtQueryInformationProcess failed: {status:#x}"));
        }
        let mut base_buf = [0u8; 8];
        unsafe { read_remote(pi.hProcess, pbi.peb_base_address + 0x10, &mut base_buf)? };
        let base = usize::from_le_bytes(base_buf);
        if base == 0 {
            return Err("Remote ImageBaseAddress is 0".into());
        }

        // Verify all guards before patching
        for g in &layout.guards {
            let mut actual = vec![0u8; g.expected.len()];
            unsafe { read_remote(pi.hProcess, base + g.rva as usize, &mut actual)? };
            if actual != g.expected {
                return Err("agy changed after inspection; refusing to patch.".into());
            }
        }

        // 1. catalog
        let cat_patch = jmp_patch(base + layout.catalog as usize, base + layout.catalog_target as usize, 5)?;
        unsafe { write_remote(pi.hProcess, base + layout.catalog as usize, &cat_patch)? };

        // 2. lookup
        let lookup_va = base + layout.lookup as usize;
        let mut lookup_orig = [0u8; 10];
        unsafe { read_remote(pi.hProcess, lookup_va, &mut lookup_orig)? };
        if &lookup_orig[0..6] != &[0x49, 0x3b, 0x66, 0x10, 0x0f, 0x86] {
            return Err("Unexpected lookup prologue bytes".into());
        }
        let orig_jbe_disp = i32::from_le_bytes([lookup_orig[6], lookup_orig[7], lookup_orig[8], lookup_orig[9]]);
        let orig_jbe_target = (lookup_va as i64 + 10 + orig_jbe_disp as i64) as usize;
        let thunk_va = unsafe { alloc_near(pi.hProcess, lookup_va, 256)? };
        let mut thunk = Vec::with_capacity(64);
        thunk.extend_from_slice(&[0x81, 0xf9, 0x83, 0x06, 0x00, 0x00, 0x75, 0x05, 0xb9, 0xbb, 0x05, 0x00, 0x00]);
        thunk.extend_from_slice(&[0x81, 0xf9, 0x85, 0x06, 0x00, 0x00, 0x75, 0x05, 0xb9, 0xb5, 0x05, 0x00, 0x00]);
        thunk.extend_from_slice(&[0x49, 0x3b, 0x66, 0x10, 0x0f, 0x86]);
        thunk.extend_from_slice(&rel32(thunk_va + thunk.len() + 4, orig_jbe_target)?);
        thunk.push(0xe9);
        thunk.extend_from_slice(&rel32(thunk_va + thunk.len() + 4, lookup_va + 10)?);
        unsafe {
            write_remote(pi.hProcess, thunk_va, &thunk)?;
            write_remote(pi.hProcess, lookup_va, &jmp_patch(lookup_va, thunk_va, 10)?)?;
        }

        // 3. preconditions
        let pre_va = base + layout.preconditions as usize;
        let child_va = unsafe { alloc_near(pi.hProcess, pre_va, 256)? };
        let mut cc = Vec::with_capacity(64);
        cc.extend_from_slice(&[0x48, 0x83, 0xbb]);
        cc.extend_from_slice(&layout.child_offset.to_le_bytes());
        cc.push(0x00);
        // je valid (offset to valid = 35 bytes: 3+2+7+2+10+2+7+2+3+2 = 40? Let's compute dynamically!)
        let valid_disp_pos = cc.len() + 1;
        cc.extend_from_slice(&[0x74, 0x00]);
        let mut dis_disp_positions = Vec::new();
        cc.extend_from_slice(&[0x48, 0x85, 0xc0]);
        dis_disp_positions.push(cc.len() + 1);
        cc.extend_from_slice(&[0x74, 0x00]);
        cc.extend_from_slice(&[0x48, 0x8b, 0x50, 0x08, 0x48, 0x85, 0xd2]);
        dis_disp_positions.push(cc.len() + 1);
        cc.extend_from_slice(&[0x74, 0x00]);
        cc.extend_from_slice(&[0x48, 0x8b, 0x92]);
        cc.extend_from_slice(&layout.plan_offset.to_le_bytes());
        cc.extend_from_slice(&[0x48, 0x85, 0xd2]);
        dis_disp_positions.push(cc.len() + 1);
        cc.extend_from_slice(&[0x74, 0x00]);
        cc.extend_from_slice(&[0x48, 0x8b, 0x52, 0x08, 0x48, 0x85, 0xd2]);
        dis_disp_positions.push(cc.len() + 1);
        cc.extend_from_slice(&[0x74, 0x00]);
        cc.extend_from_slice(&[0x83, 0x3a, 0x00]);
        dis_disp_positions.push(cc.len() + 1);
        cc.extend_from_slice(&[0x74, 0x00]);
        let valid_off = cc.len();
        cc.push(0xe9);
        cc.extend_from_slice(&rel32(child_va + cc.len() + 4, base + layout.child_valid as usize)?);
        let dis_off = cc.len();
        cc.push(0xe9);
        cc.extend_from_slice(&rel32(child_va + cc.len() + 4, base + layout.child_disabled as usize)?);
        cc[valid_disp_pos] = (valid_off - (valid_disp_pos + 1)) as u8;
        for p in dis_disp_positions {
            cc[p] = (dis_off - (p + 1)) as u8;
        }
        unsafe {
            write_remote(pi.hProcess, child_va, &cc)?;
            write_remote(pi.hProcess, pre_va, &jmp_patch(pre_va, child_va, 10)?)?;
        }

        // 4. adjust
        let adj_va = base + layout.adjust as usize;
        let mut adj_orig = [0u8; 5];
        unsafe { read_remote(pi.hProcess, adj_va, &mut adj_orig)? };
        if adj_orig != [0x48, 0x85, 0xdb, 0x74, 0x05] {
            return Err("Unexpected adjust prologue bytes".into());
        }
        let adjusted_va = unsafe { alloc_near(pi.hProcess, adj_va, 256)? };
        let mut adj = Vec::with_capacity(64);
        let mut orig_disp_positions = Vec::new();
        adj.extend_from_slice(&[0x48, 0x8b, 0x50, 0x08, 0x48, 0x85, 0xd2]);
        orig_disp_positions.push(adj.len() + 1);
        adj.extend_from_slice(&[0x74, 0x00]);
        adj.extend_from_slice(&[0x48, 0x8b, 0x92]);
        adj.extend_from_slice(&layout.plan_offset.to_le_bytes());
        adj.extend_from_slice(&[0x48, 0x85, 0xd2]);
        orig_disp_positions.push(adj.len() + 1);
        adj.extend_from_slice(&[0x74, 0x00]);
        adj.extend_from_slice(&[0x48, 0x8b, 0x52, 0x08, 0x48, 0x85, 0xd2]);
        orig_disp_positions.push(adj.len() + 1);
        adj.extend_from_slice(&[0x74, 0x00]);
        adj.extend_from_slice(&[0x83, 0x3a, 0x00]);
        orig_disp_positions.push(adj.len() + 1);
        adj.extend_from_slice(&[0x74, 0x00]);
        adj.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]);
        adj.push(0xe9);
        adj.extend_from_slice(&rel32(adjusted_va + adj.len() + 4, base + layout.adjust_target as usize)?);
        let orig_off = adj.len();
        for p in orig_disp_positions {
            adj[p] = (orig_off - (p + 1)) as u8;
        }
        // Relocate `test rbx, rbx` (3) + `jz +5` (target adj_va + 10) -> `test rbx, rbx` + `jz rel32(adj_va + 10)` + `jmp adj_va + 5`
        adj.extend_from_slice(&[0x48, 0x85, 0xdb, 0x0f, 0x84]);
        adj.extend_from_slice(&rel32(adjusted_va + adj.len() + 4, adj_va + 10)?);
        adj.push(0xe9);
        adj.extend_from_slice(&rel32(adjusted_va + adj.len() + 4, adj_va + 5)?);
        unsafe {
            write_remote(pi.hProcess, adjusted_va, &adj)?;
            write_remote(pi.hProcess, adj_va, &jmp_patch(adj_va, adjusted_va, 5)?)?;
        }

        // 5. resolve
        let res_va = base + layout.resolve as usize;
        let mut res_orig = [0u8; 8];
        unsafe { read_remote(pi.hProcess, res_va, &mut res_orig)? };
        if res_orig != [0x48, 0x8b, 0x9c, 0x24, 0xf0, 0x00, 0x00, 0x00] {
            return Err("Unexpected resolve instruction bytes".into());
        }
        let resolved_va = unsafe { alloc_near(pi.hProcess, res_va, 256)? };
        let mut res = Vec::with_capacity(64);
        let mut res_disp_positions = Vec::new();
        res.extend_from_slice(&[0x48, 0x8b, 0x94, 0x24, 0x08, 0x01, 0x00, 0x00, 0x48, 0x85, 0xd2]);
        res_disp_positions.push(res.len() + 1);
        res.extend_from_slice(&[0x74, 0x00]);
        res.extend_from_slice(&[0x48, 0x8b, 0x52, 0x08, 0x48, 0x85, 0xd2]);
        res_disp_positions.push(res.len() + 1);
        res.extend_from_slice(&[0x74, 0x00]);
        res.extend_from_slice(&[0x48, 0x83, 0xba]);
        res.extend_from_slice(&layout.plan_offset.to_le_bytes());
        res.push(0x00);
        res_disp_positions.push(res.len() + 1);
        res.extend_from_slice(&[0x74, 0x00]);
        res.extend_from_slice(&[0xb8, 0xbb, 0x05, 0x00, 0x00]);
        let res_orig_off = res.len();
        for p in res_disp_positions {
            res[p] = (res_orig_off - (p + 1)) as u8;
        }
        res.extend_from_slice(&res_orig);
        res.push(0xe9);
        res.extend_from_slice(&rel32(resolved_va + res.len() + 4, res_va + 8)?);
        unsafe {
            write_remote(pi.hProcess, resolved_va, &res)?;
            write_remote(pi.hProcess, res_va, &jmp_patch(res_va, resolved_va, 8)?)?;
            FlushInstructionCache(pi.hProcess, null(), 0);
            ResumeThread(pi.hThread);
            WaitForSingleObject(pi.hProcess, INFINITE);
        }

        let mut exit_code = 0u32;
        unsafe { GetExitCodeProcess(pi.hProcess, &mut exit_code) };
        Ok(exit_code)
    })();

    unsafe {
        SetConsoleCtrlHandler(Some(console_ctrl_handler), 0);
        CHILD_HANDLE.store(0, Ordering::SeqCst);
        if result.is_err() || INTERRUPTED.load(Ordering::SeqCst) {
            TerminateProcess(pi.hProcess, 1);
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    result
}
