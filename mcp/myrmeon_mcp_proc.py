#!/usr/bin/env python3
"""Cross-platform process liveness / termination helpers.

IMPORTANT (Windows): ``os.kill(pid, 0)`` is NOT an existence check on Windows - CPython
implements it with ``TerminateProcess`` and would actually kill the target. Everything
in the management facade/probes therefore uses this module, which opens the process with
``PROCESS_QUERY_LIMITED_INFORMATION`` and reads its exit code instead (``STILL_ACTIVE``).

The MCP facade must never signal a trading-service-like process it does not own; these
helpers are only used for the facade's own durable-task children and for probe
assertions on processes the probe itself started.
"""

from __future__ import annotations

import os
import subprocess
import sys

if os.name == "nt":  # pragma: no cover - Windows-only branch
    import ctypes
    from ctypes import wintypes

    _PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    _PROCESS_TERMINATE = 0x0001
    _STILL_ACTIVE = 259
    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    _kernel32.OpenProcess.restype = wintypes.HANDLE
    _kernel32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
    _kernel32.GetExitCodeProcess.restype = wintypes.BOOL
    _kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    _kernel32.CloseHandle.restype = wintypes.BOOL
    _kernel32.TerminateProcess.argtypes = [wintypes.HANDLE, wintypes.UINT]
    _kernel32.TerminateProcess.restype = wintypes.BOOL


def start_windows_supervisor(argv, directory, environment):
    """Launch the existing Supervisor outside the Windows stdio client's job."""
    import pythoncom
    from pywintypes import com_error
    from win32com.client import GetObject

    def create():
        wmi = GetObject(r"winmgmts:{impersonationLevel=impersonate}!\\.\root\cimv2")
        startup = wmi.Get("Win32_ProcessStartup").SpawnInstance_()
        startup.ShowWindow = 0
        startup.CreateFlags = subprocess.CREATE_NO_WINDOW | 0x01000000  # CREATE_BREAKAWAY_FROM_JOB
        startup.EnvironmentVariables = tuple(f"{key}={value}" for key, value in environment.items())
        process = wmi.Get("Win32_Process")
        arguments = process.Methods_("Create").InParameters.SpawnInstance_()
        arguments.CommandLine = subprocess.list2cmdline([os.fspath(value) for value in argv])
        arguments.CurrentDirectory = os.fspath(directory)
        arguments.ProcessStartupInformation = startup
        reply = process.ExecMethod_("Create", arguments)
        status = reply.Properties_("ReturnValue").Value
        if status:
            raise OSError(f"Windows Supervisor launch returned {status}")
        return int(reply.Properties_("ProcessId").Value)

    pythoncom.CoInitialize()
    try:
        return create()
    except com_error as error:
        raise OSError(f"Windows Supervisor launch failed (HRESULT {error.hresult:#x})") from error
    finally:
        pythoncom.CoUninitialize()


def cancel_owned_backtest(process: subprocess.Popen) -> int:
    """Signal a child whose Popen handle is still owned. Return its cancellation exit code."""
    if os.name != "nt":
        import signal

        process.kill()
        return -signal.SIGKILL
    # The Popen handle pins the Windows process object (and PID) until closed.
    # A dedicated exit code distinguishes termination from Replay's native error exits.
    exit_code = 0x4D595243
    handle = _kernel32.OpenProcess(_PROCESS_TERMINATE, False, process.pid)
    if not handle:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        if not _kernel32.TerminateProcess(handle, exit_code):
            raise ctypes.WinError(ctypes.get_last_error())
    finally:
        _kernel32.CloseHandle(handle)
    return exit_code


def pid_alive(pid: int) -> bool:
    """True only when the process exists and has not exited."""
    if not isinstance(pid, int) or pid <= 0:
        return False
    if os.name == "nt":  # pragma: no cover - Windows-only branch
        handle = _kernel32.OpenProcess(_PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
        if not handle:
            return False
        try:
            code = wintypes.DWORD()
            if not _kernel32.GetExitCodeProcess(handle, ctypes.byref(code)):
                return False
            return code.value == _STILL_ACTIVE
        finally:
            _kernel32.CloseHandle(handle)
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False
    return True


def kill(pid: int) -> None:
    """Forcefully terminate a process this facade/probe actually started."""
    if not pid_alive(pid):
        return
    if os.name == "nt":  # pragma: no cover - Windows-only branch
        subprocess.run(
            ["taskkill", "/F", "/PID", str(pid)],
            capture_output=True,
            shell=False,
        )
        return
    try:
        import signal

        os.kill(pid, signal.SIGKILL)
    except OSError:
        pass


def terminate(pid: int, timeout_s: float = 10.0) -> None:
    """Ask the process to exit, then force it if it did not."""
    if not pid_alive(pid):
        return
    if os.name == "nt":  # pragma: no cover - Windows-only branch
        subprocess.run(
            ["taskkill", "/PID", str(pid)],
            capture_output=True,
            shell=False,
        )
    else:
        import signal

        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            return
    import time

    deadline = time.time() + timeout_s
    while pid_alive(pid) and time.time() < deadline:
        time.sleep(0.05)
    if pid_alive(pid):
        kill(pid)


def main(argv: list[str]) -> int:
    """Tiny CLI used by evidence scripts: `python myrmeon_mcp_proc.py alive <pid>`."""
    if len(argv) < 3 or argv[1] not in ("alive", "kill", "terminate"):
        print("usage: myrmeon_mcp_proc.py alive|kill|terminate <pid>", file=sys.stderr)
        return 2
    pid = int(argv[2])
    if argv[1] == "alive":
        print("true" if pid_alive(pid) else "false")
        return 0
    if argv[1] == "kill":
        kill(pid)
    else:
        terminate(pid)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
