"""Check local runtime identity, optional UI health, and real MCP stdio discovery."""
import argparse
import asyncio
import json
import os
from pathlib import Path
import subprocess
import sys
from urllib.request import ProxyHandler, build_opener

from mcp import Client, StdioServerParameters


def server_parameters(root, settings=None):
    settings = settings if settings is not None else {
        key: value for key, value in os.environ.items()
        if key.startswith("MYRMEON_") or key.upper() in (
            "PATH", "LOCALAPPDATA", "HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "SSL_CERT_FILE"
        )
    }
    return StdioServerParameters(command=sys.executable,
        args=[str(root / "src/myrmeon/runtime/mcp_server.py")],
        env={**settings, "PYTHONUTF8": "1", "PYTHONDONTWRITEBYTECODE": "1"}, cwd=str(root))


async def diagnose(root, port):
    version = subprocess.check_output([root / "bin/myrmeon-control.exe", "--version"],
                                      text=True, encoding="utf-8").strip()
    async with Client(server_parameters(root), mode="legacy", read_timeout_seconds=15) as client:
        tools = [tool.name for tool in (await client.list_tools()).tools]
        reply = await client.call_tool("get_session_context", {})
        activity = dict(reply.structured_content or {})
        activity.pop("documents", None)
        if not activity.get("ok") and activity.get("error") != "PERMISSION_DENIED":
            raise RuntimeError(f"get_session_context failed: {activity.get('error', 'INVALID_REPLY')}")
    result = {"control": version, "tool_count": len(tools), "tools": sorted(tools), "activity": activity}
    if port is not None:
        opener = build_opener(ProxyHandler({}))
        with opener.open(f"http://127.0.0.1:{port}/_stcore/health", timeout=4) as response:
            result["ui_http"] = response.status
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ui-port", type=int)
    args = parser.parse_args()
    if args.ui_port is not None and not 1024 <= args.ui_port <= 65535:
        parser.error("expected a UI port in 1024..65535")
    print(json.dumps(asyncio.run(diagnose(Path(__file__).resolve().parents[1], args.ui_port)), indent=2))


if __name__ == "__main__":
    main()
