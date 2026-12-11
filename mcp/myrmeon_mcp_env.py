"""Resolve one set of operator settings during the stdio server's startup."""
from collections.abc import Mapping
import os
from pathlib import Path


def setting(name: str, environ: Mapping[str, str] = os.environ) -> str:
    return environ.get(name, "")


def user_dirs() -> tuple[Path, Path]:
    if os.name == "nt":
        local = Path(os.environ.get("LOCALAPPDATA") or Path.home() / "AppData" / "Local")
        root = local / "Myrmeon"
        return root / "config", root / "data"
    config = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config")
    data = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local" / "share")
    return config / "myrmeon", data / "myrmeon"
