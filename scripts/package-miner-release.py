#!/usr/bin/env python3
"""Package the one-click BBC pool miner for Windows or Linux.

Each archive holds the two release binaries, a launcher, and README-MINER.txt
at the archive root. Timestamps and owners are fixed so a rebuild of the same
binaries produces the same archive bytes.
"""

from __future__ import annotations

import argparse
import gzip
import io
import stat
import tarfile
import zipfile
from pathlib import Path

EPOCH = 1_577_836_800  # 2020-01-01 00:00:00 UTC
ZIP_DATE = (2020, 1, 1, 0, 0, 0)

README_WINDOWS = """\
BBC Miner 2 (BBC pool miner)
Mine on BBC mainnet. Pool #1 fee: 0%. Pool #2 fee: 0.1%.

1. Double-click start-pool-miner.bat
2. Paste your bbc1q... payout address
3. Click Start

Watch live stats and payouts at https://pool.blazarforce.net/ (Pool #1)
or https://pool2.blazarforce.net/ (Pool #2)
Pool #1 fee: 0%. Pool #2 fee: 0.1%.

Leave the console window open while you mine. Closing it stops the miner.

CHOOSE A POOL
- Pool #1, 0% fee: pool.blazarforce.net (GPU port 3333, CPU port 3334)
- Pool #2, 0.1% fee: pool2.blazarforce.net (GPU port 3335, CPU port 3336)
- Custom: type any pool host:port
In the Pool card, pick Pool #1, Pool #2 or Custom. The picker sets the right
port for your GPU or CPU backend and remembers your choice.
CPU mining is easy to start, slow to earn.


NEW IN BBC MINER 2
- GPU and CPU usage: use the Usage slider or the 10%, 25%, 50%, 80% and 100%
  presets to control how hard the miner works. You can pause without closing it.
  Command line: --gpu-usage or --cpu-usage, from 1 to 100.
- Built-in wallet (optional): scroll to Wallet to create a new wallet or import
  an existing .keystore file, such as one from the solo miner.
- Receive: the Wallet panel shows your receive address and a QR code. Click
  "Use as payout address" to receive pool payouts there. Balance and recent
  activity refresh every 20 seconds.
- Send: use the Send form in the Wallet panel and review the simulated transfer
  and fee before confirming. Sends use the public node
  https://rpc.blazarforce.net/rpc by default, so you do not need your own node.
  You can choose your own node under "Node for sending".
- Color theme: switch between Gold (default) and Classic (the original purple)
  at the top of the miner page. Your choice is saved.
- GPU shares: each GPU run keeps up to 64 candidate shares (previously 4),
  reducing lost shares at low difficulty. If any are still dropped, the miner
  logs a warning, at most every 10 seconds, and logs any remainder when stopped.

WALLET BACKUP
Keep a backup of your encrypted key file and remember its password. There is no
recovery phrase. Never share your key file or password.
Key files are stored in the wallets folder of %APPDATA%\\bbc-pool-miner.
"""

README_LINUX = """\
BBC Miner 2 (BBC pool miner)
Mine on BBC mainnet. Pool #1 fee: 0%. Pool #2 fee: 0.1%.

1. Run ./start-pool-miner.sh
2. Paste your bbc1q... payout address
3. Click Start

Watch live stats and payouts at https://pool.blazarforce.net/ (Pool #1)
or https://pool2.blazarforce.net/ (Pool #2)
Pool #1 fee: 0%. Pool #2 fee: 0.1%.

Leave the terminal open while you mine. Closing it stops the miner.

CHOOSE A POOL
- Pool #1, 0% fee: pool.blazarforce.net (GPU port 3333, CPU port 3334)
- Pool #2, 0.1% fee: pool2.blazarforce.net (GPU port 3335, CPU port 3336)
- Custom: type any pool host:port
In the Pool card, pick Pool #1, Pool #2 or Custom. The picker sets the right
port for your GPU or CPU backend and remembers your choice.
CPU mining is easy to start, slow to earn.


NEW IN BBC MINER 2
- GPU and CPU usage: use the Usage slider or the 10%, 25%, 50%, 80% and 100%
  presets to control how hard the miner works. You can pause without closing it.
  Command line: --gpu-usage or --cpu-usage, from 1 to 100.
- Built-in wallet (optional): scroll to Wallet to create a new wallet or import
  an existing .keystore file, such as one from the solo miner.
- Receive: the Wallet panel shows your receive address and a QR code. Click
  "Use as payout address" to receive pool payouts there. Balance and recent
  activity refresh every 20 seconds.
- Send: use the Send form in the Wallet panel and review the simulated transfer
  and fee before confirming. Sends use the public node
  https://rpc.blazarforce.net/rpc by default, so you do not need your own node.
  You can choose your own node under "Node for sending".
- Color theme: switch between Gold (default) and Classic (the original purple)
  at the top of the miner page. Your choice is saved.
- GPU shares: each GPU run keeps up to 64 candidate shares (previously 4),
  reducing lost shares at low difficulty. If any are still dropped, the miner
  logs a warning, at most every 10 seconds, and logs any remainder when stopped.

WALLET BACKUP
Keep a backup of your encrypted key file and remember its password. There is no
recovery phrase. Never share your key file or password.
"""

BAT = (
    "@echo off\r\n"
    'cd /d "%~dp0"\r\n'
    "bbc-pool-miner-ui.exe\r\n"
    "if errorlevel 1 (\r\n"
    "  echo.\r\n"
    "  echo BBC Miner 2 exited with an error. Read the message above.\r\n"
    "  pause\r\n"
    ")\r\n"
)

SH = """\
#!/bin/sh
cd "$(dirname "$0")" || exit 1
exec ./bbc-pool-miner-ui
"""


def read_bin(directory: Path, name: str) -> bytes:
    path = directory / name
    if not path.is_file():
        raise SystemExit(f"missing binary: {path}")
    data = path.read_bytes()
    if not data:
        raise SystemExit(f"empty binary: {path}")
    return data


def write_zip(dest: Path, files: list[tuple[str, bytes, int]]) -> None:
    ordered = sorted(files, key=lambda item: item[0])
    with zipfile.ZipFile(dest, "w") as archive:
        for name, data, mode in ordered:
            info = zipfile.ZipInfo(filename=name, date_time=ZIP_DATE)
            info.compress_type = zipfile.ZIP_DEFLATED
            info.create_system = 3
            info.external_attr = (mode & 0xFFFF) << 16
            archive.writestr(info, data)


def write_tar_gz(dest: Path, files: list[tuple[str, bytes, int]]) -> None:
    ordered = sorted(files, key=lambda item: item[0])
    with dest.open("wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=EPOCH) as gz:
            with tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as archive:
                for name, data, mode in ordered:
                    info = tarfile.TarInfo(name=name)
                    info.size = len(data)
                    info.mtime = EPOCH
                    info.mode = mode
                    info.uid = 0
                    info.gid = 0
                    info.uname = ""
                    info.gname = ""
                    info.type = tarfile.REGTYPE
                    archive.addfile(info, io.BytesIO(data))


def pack_windows(bin_dir: Path, out_dir: Path) -> Path:
    files = [
        ("bbc-pool-miner.exe", read_bin(bin_dir, "bbc-pool-miner.exe"), 0o755),
        ("bbc-pool-miner-ui.exe", read_bin(bin_dir, "bbc-pool-miner-ui.exe"), 0o755),
        ("start-pool-miner.bat", BAT.encode("ascii"), 0o644),
        ("README-MINER.txt", README_WINDOWS.replace("\n", "\r\n").encode("ascii"), 0o644),
    ]
    out_dir.mkdir(parents=True, exist_ok=True)
    dest = out_dir / "bbc-pool-miner-windows-x86_64.zip"
    write_zip(dest, files)
    return dest


def pack_linux(bin_dir: Path, out_dir: Path) -> Path:
    files = [
        ("bbc-pool-miner", read_bin(bin_dir, "bbc-pool-miner"), 0o755),
        ("bbc-pool-miner-ui", read_bin(bin_dir, "bbc-pool-miner-ui"), 0o755),
        ("start-pool-miner.sh", SH.encode("ascii"), 0o755),
        ("README-MINER.txt", README_LINUX.encode("ascii"), 0o644),
    ]
    out_dir.mkdir(parents=True, exist_ok=True)
    dest = out_dir / "bbc-pool-miner-linux-x86_64.tar.gz"
    write_tar_gz(dest, files)
    return dest


def list_members(path: Path) -> None:
    if path.suffix == ".zip":
        with zipfile.ZipFile(path) as archive:
            for info in archive.infolist():
                print(f"{info.file_size:10}  {info.filename}")
        return
    with tarfile.open(path, "r:gz") as archive:
        for info in archive.getmembers():
            print(f"{info.size:10}  {stat.filemode(stat.S_IFREG | info.mode)}  {info.name}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--os", required=True, choices=("windows", "linux"))
    parser.add_argument("--bin-dir", required=True, type=Path)
    parser.add_argument("--out-dir", required=True, type=Path)
    args = parser.parse_args()
    if args.os == "windows":
        dest = pack_windows(args.bin_dir, args.out_dir)
    else:
        dest = pack_linux(args.bin_dir, args.out_dir)
    print(dest)
    list_members(dest)


if __name__ == "__main__":
    main()
