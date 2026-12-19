param(
    [string]$ExePath = "target/release/winbeautify.exe",
    [int]$WarmupSeconds = 5,
    [int]$SampleSeconds = 12,
    [double]$MaxPrivWsMb = 25.0,
    [int]$MaxHandleGrowth = 25
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $ExePath)) {
    throw "Executable not found: $ExePath. Run 'cargo build --release -p winbeautify -p beautify-taskbar-tap' first."
}

$resolved = (Resolve-Path $ExePath).Path

$py = @'
import ctypes, ctypes.wintypes as wt, json, subprocess, sys, time

exe_path, warmup_s, sample_s, max_priv_mb, max_handle_growth = (
    sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), float(sys.argv[4]), int(sys.argv[5])
)

k32 = ctypes.windll.kernel32
psapi = ctypes.windll.psapi
k32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
k32.OpenProcess.restype = wt.HANDLE
k32.CloseHandle.argtypes = [wt.HANDLE]
k32.GetProcessHandleCount.argtypes = [wt.HANDLE, ctypes.POINTER(wt.DWORD)]
psapi.EnumProcessModules.argtypes = [wt.HANDLE, ctypes.POINTER(wt.HMODULE), wt.DWORD, ctypes.POINTER(wt.DWORD)]
psapi.GetModuleBaseNameW.argtypes = [wt.HANDLE, wt.HMODULE, wt.LPWSTR, wt.DWORD]
psapi.GetModuleBaseNameW.restype = wt.DWORD
psapi.QueryWorkingSet.argtypes = [wt.HANDLE, ctypes.c_void_p, wt.DWORD]
psapi.GetProcessMemoryInfo.argtypes = [wt.HANDLE, ctypes.c_void_p, wt.DWORD]

class THREADENTRY32(ctypes.Structure):
    _fields_ = [
        ("dwSize", wt.DWORD),
        ("cntUsage", wt.DWORD),
        ("th32ThreadID", wt.DWORD),
        ("th32OwnerProcessID", wt.DWORD),
        ("tpBasePri", wt.LONG),
        ("tpDeltaPri", wt.LONG),
        ("dwFlags", wt.DWORD),
    ]

k32.CreateToolhelp32Snapshot.argtypes = [wt.DWORD, wt.DWORD]
k32.CreateToolhelp32Snapshot.restype = wt.HANDLE
k32.Thread32First.argtypes = [wt.HANDLE, ctypes.POINTER(THREADENTRY32)]
k32.Thread32Next.argtypes = [wt.HANDLE, ctypes.POINTER(THREADENTRY32)]

def count_threads(pid):
    snap = k32.CreateToolhelp32Snapshot(0x4, 0)
    if snap == wt.HANDLE(-1).value or not snap:
        return -1
    te = THREADENTRY32()
    te.dwSize = ctypes.sizeof(te)
    n = 0
    if k32.Thread32First(snap, ctypes.byref(te)):
        while True:
            if te.th32OwnerProcessID == pid:
                n += 1
            if not k32.Thread32Next(snap, ctypes.byref(te)):
                break
    k32.CloseHandle(snap)
    return n

class PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
    _fields_ = [
        ("cb", wt.DWORD),
        ("PageFaultCount", wt.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
    ]

class PSAPI_WORKING_SET_BLOCK(ctypes.Union):
    _fields_ = [("Flags", ctypes.c_size_t)]

class PSAPI_WORKING_SET_INFORMATION(ctypes.Structure):
    _fields_ = [("NumberOfEntries", ctypes.c_size_t), ("WorkingSetInfo", PSAPI_WORKING_SET_BLOCK * 1)]

def query_private_ws_mb(hproc):
    cap = 131072
    while True:
        buf = (ctypes.c_size_t * (cap + 1))()
        ok = psapi.QueryWorkingSet(hproc, buf, ctypes.sizeof(buf))
        if ok:
            n = buf[0]
            # Shared bit is bit 8 (0x100) on Windows x64 WORKING_SET_BLOCK
            priv = sum(1 for i in range(1, n + 1) if (buf[i] & 0x100) == 0)
            return priv * 4096 / (1024 * 1024)
        err = k32.GetLastError()
        if err == 24 and cap < 1 << 22:  # ERROR_BAD_LENGTH
            cap *= 2
            continue
        return -1.0

def loaded_dlls(hproc):
    mods = (wt.HMODULE * 1024)()
    needed = wt.DWORD()
    names = set()
    if psapi.EnumProcessModules(hproc, mods, ctypes.sizeof(mods), ctypes.byref(needed)):
        count = needed.value // ctypes.sizeof(wt.HMODULE)
        buf = ctypes.create_unicode_buffer(260)
        for i in range(count):
            if psapi.GetModuleBaseNameW(hproc, mods[i], buf, 260):
                names.add(buf.value.lower())
    return names

def sample(hproc, pid):
    pmc = PROCESS_MEMORY_COUNTERS_EX()
    pmc.cb = ctypes.sizeof(pmc)
    psapi.GetProcessMemoryInfo(hproc, ctypes.byref(pmc), pmc.cb)
    handles = wt.DWORD()
    k32.GetProcessHandleCount(hproc, ctypes.byref(handles))
    return {
        "priv_ws_mb": round(query_private_ws_mb(hproc), 2),
        "ws_mb": round(pmc.WorkingSetSize / (1024 * 1024), 2),
        "priv_bytes_mb": round(pmc.PrivateUsage / (1024 * 1024), 2),
        "handles": int(handles.value),
        "threads": count_threads(pid),
    }

proc = subprocess.Popen([exe_path, "--updated"])
try:
    hproc = k32.OpenProcess(0x0400 | 0x0010, False, proc.pid)
    time.sleep(warmup_s)
    s1 = sample(hproc, proc.pid)
    time.sleep(sample_s)
    s2 = sample(hproc, proc.pid)
    dlls = loaded_dlls(hproc)
    k32.CloseHandle(hproc)

    bad_dlls = [d for d in ("nvwgf2umx.dll", "nvgpucomp64.dll", "windows.globalization.dll") if d in dlls]
    handle_growth = s2["handles"] - s1["handles"]
    print(f"T+{warmup_s:02d}s : PrivWS={s1['priv_ws_mb']} MB | WS={s1['ws_mb']} MB | PrivBytes={s1['priv_bytes_mb']} MB | Threads={s1['threads']} | Handles={s1['handles']}")
    print(f"T+{warmup_s+sample_s:02d}s : PrivWS={s2['priv_ws_mb']} MB | WS={s2['ws_mb']} MB | PrivBytes={s2['priv_bytes_mb']} MB | Threads={s2['threads']} | Handles={s2['handles']} (delta={handle_growth:+d})")
    print(f"DLLs={len(dlls)} | DisallowedLoaded={bad_dlls}")

    errors = []
    if s2["priv_ws_mb"] > max_priv_mb:
        errors.append(f"PrivWS {s2['priv_ws_mb']} MB exceeds budget {max_priv_mb} MB")
    if bad_dlls:
        errors.append(f"Unexpected heavy DLLs loaded: {bad_dlls}")
    if handle_growth > max_handle_growth:
        errors.append(f"Handle growth {handle_growth} exceeds {max_handle_growth}")
    if errors:
        for e in errors:
            print("FAIL:", e, file=sys.stderr)
        sys.exit(1)
    print("PASS: memory, DLL, and handle regression checks passed.")
finally:
    proc.terminate()
    try:
        proc.wait(timeout=3)
    except subprocess.TimeoutExpired:
        proc.kill()
'@

$tmp = [System.IO.Path]::Combine([System.IO.Path]::GetTempPath(), "wb-bench-mem-$PID.py")
try {
    Set-Content -Path $tmp -Value $py -Encoding utf8
    & python $tmp $resolved $WarmupSeconds $SampleSeconds $MaxPrivWsMb $MaxHandleGrowth
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally {
    Remove-Item -Path $tmp -Force -ErrorAction SilentlyContinue
}
