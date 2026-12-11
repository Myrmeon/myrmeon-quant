"""Start the Myrmeon SDK stdio server from a checkout or installed release."""
from pathlib import Path
import sys


def main() -> int:
    sys.dont_write_bytecode = True
    modules = Path(__file__).resolve().parents[3] / "mcp"
    sys.path.insert(0, str(modules))
    from myrmeon_mcp_server import main as serve
    return serve()


if __name__ == "__main__":
    raise SystemExit(main())
