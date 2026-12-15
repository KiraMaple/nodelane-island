"""从当前 workspace 的 Windows 安装包生成并签名 latest.json。"""
import argparse
import hashlib
import json
import os
import subprocess
import tomllib
from datetime import datetime, timezone
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--setup", required=True, type=Path)
    parser.add_argument("--key", required=True, type=Path, help="应用专用 Ed25519 原始 32 字节种子文件")
    parser.add_argument("--notes", default="")
    args = parser.parse_args()
    setup = args.setup.resolve(strict=True)
    with (ROOT / "Cargo.toml").open("rb") as cargo:
        version = tomllib.load(cargo)["workspace"]["package"]["version"]
    parts = version.split(".")
    if len(parts) != 3 or any(not n.isdecimal() or int(n) > 65535 or str(int(n)) != n for n in parts):
        parser.error("稳定版须使用三段规范十进制版本")
    original = setup.stat()
    size = original.st_size
    if setup.name != f"Island-{version}-windows-x64-setup.exe" or not 0 < size <= 128 << 20:
        parser.error("安装包名称、版本或大小不符")
    # 只读取 PE 资源；通过环境变量传递路径，不执行安装包或把路径拼入命令。
    versions = subprocess.check_output([
        "powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
        "$v = [Diagnostics.FileVersionInfo]::GetVersionInfo($env:ISLAND_SETUP); "
        "$v.FileVersion; $v.ProductVersion",
    ], env={**os.environ, "ISLAND_SETUP": str(setup)}, text=True).splitlines()
    # Inno Setup 的版本资源有时会填充尾空格。
    if len(versions) != 2 or any(v.strip() not in (version, version + ".0") for v in versions):
        parser.error("安装包 FileVersion / ProductVersion 与 workspace 不符")
    if args.key.stat().st_size != 32:
        parser.error("应用私钥须为原始 32 字节种子")
    key = Ed25519PrivateKey.from_private_bytes(args.key.read_bytes())
    public = (ROOT / "crates/island/update-key.hex").read_text("ascii").strip()
    if key.public_key().public_bytes_raw().hex() != public:
        parser.error("应用私钥与内置公钥不匹配")
    with setup.open("rb") as file:
        digest = hashlib.file_digest(file, "sha256").hexdigest()
    current = setup.stat()
    if (size, original.st_mtime_ns) != (current.st_size, current.st_mtime_ns):
        parser.error("检查期间安装包已变化")
    timestamp = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    url = f"https://island.nodelane.net/releases/{version}/{setup.name}"
    # 紧凑 JSON 数组固定签名顺序，说明里的换行、引号等仍可无歧义地往返。
    payload = ["app", 1, "stable", version, timestamp, args.notes, "windows-x64", url, size, digest]
    message = json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode()
    target = dict(url=url, size=size, sha256=digest, signature=key.sign(message).hex())
    latest = dict(version=version, published_at=timestamp, notes=args.notes, targets={"windows-x64": target})
    result = dict(schema=1, channel="stable", latest=latest)
    content = (json.dumps(result, ensure_ascii=False, indent=2) + "\n").encode()
    if len(content) > 64 << 10:
        parser.error("更新清单超出 64 KiB")
    output = setup.with_name("latest.json")
    output.write_bytes(content)
    print(output)


if __name__ == "__main__":
    main()
