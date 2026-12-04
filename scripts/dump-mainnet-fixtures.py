#!/usr/bin/env python3

import argparse
import base64
import gzip
import json
import os
import struct
import subprocess
import tempfile
import time
import urllib.request

MAINNET_PROGRAMS = {
    "klend": "KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD",
    "jupiter": "JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4",
    "whirlpool": "whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc",
}
MAINNET_ACCOUNTS = [
    "7u3HeHxYDLhnCoErrtycNokbQYbWGzLs6JSDqGAv5PfF",
    "9DrvZvyWh1HuAoZxvYWMvkf2XCzryCpGgHqrMjyDWpmo",
    "D6q6wuQSrifJKZYpR1M8R4YawnLDtDsMmWM1NbBmgJ59",
    "Bgq7trRgVMeq33yt235zM2onQ4bRDBsY5EWiTetF4qw6",
    "B8V6WVjPxW1UGwVDfxH2d2r8SyT4cqn7dQRK6XneVa7D",
    "d4A2prbA2whesmvHaL88BH6Ewn5N4bTSU2Ze8P6Bc4Q",
    "GafNuUXj9rxGLn4y79dPu6MHSuPWeJR6UtTWuexpGh3U",
    "2UywZrUdyqs5vDchy7fKQJKau2RVyuzBev2XKGPDSiX1",
    "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
    "So11111111111111111111111111111111111111112",
    "Czfq3xZZDmsdGdUyrNLtRhGc47cXcZtLG4crryfu44zE",
    "EUuUbDcafPrmVTD5M6qoJAoyyNbihBhugADAxRMn5he9",
    "2WLWEuKDgkDUccTpbwYp1GToYktiSB1cXvreHUwiSUVP",
    "FdtvWk8j5u1a64YK2Uxk9eXxKZJTwLHDGx8aJPbJyw2Q",
    "6hA1LN1fzCiXqymDiQXeBFn5da1b7STP1L7JmDc6hR3M",
    "D3461zSTVPNdBFPRk2b6zpqQ93g2LW5Kw2potgMdxNJP",
    "GGztQqQ6pCPaJQnNpXBgELr5cs3WwDakRbh1iEMzjgSJ",
    "g7dD1FHSemkUQrX1Eak37wzvDjscgBW2pFCENwjLdMX",
    "DVCeozFGbe6ew3eWTnZByjHeYqTq1cvbrB7JJhkLxaRJ",
    "D5YqVMoSxnqeZAKAUUE1Dm3bmjtdxQ5DCF356ozqN9cM",
    "EW9diL91VgHY5i9qYScz53W3PihQPSnPoMtAKCo1Bs7J",
    "3nnVbsCfN1mwUk2XSLCnjzY3bDDTdzpnKjvRmd8nESS2",
]
PERENA_PROGRAMS = {
    "perena": "save8RQVPMWNTzU18t3GBvBkN9hT7jsGjiCQ28FpD9H",
}
PERENA_ACCOUNTS = [
    "ECJGrTZ6QYMEwiEAnL4oReWF126uc22e9Lojy9qyCjHT",
    "2YH9QB7qmEBgekeXH4C36L2dwMPfLdoPi5DDxeTi1kyP",
    "FbsiAonbNrC3EKWMrZxx9iSc5Q7e7zSAkro4tD8dQQJS",
    "EAf7PeuCxhMN9gEhE1Gagmj28krmu3wEqCLMbqpSTVqg",
    "EgewZEt58TFvMBKKXpfoCT2Vg7JBUAtXXLdzcgmMvh5U",
    "CSYjpGjrZZVUDshaCcMZYNB7JNnVHFwNFgzbUeFScSXj",
    "star9agSpjiFe3M49B3RniVU4CMBBEK3Qnaqn3RGiFM",
    "3AJYCjrhKitmBd8tRUurPA5dGHCAQh6A8L9DkuSC37Rm",
    "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
]
JUPUSD_ACCOUNTS = [
    "4tgA77vUnDaTADqGJYhJYT1Qf8nnukxFGohoXR3tzPau",
    "54eSoHwJuLmxe2UoAwY9xdRGq1XuM3boyJTR8U3UzKVi",
    "CkcBJu27QniQYkW4G71Mhc5gw8JgWdwMirDqSgzNbqaD",
    "AJStqiCWhz9QnP92MLY7MHhKjek35iEcSWVrr4sWnH85",
    "HXAJQS24ZjGFWuTpU5Dio6zyipyhVe7PF91uaBxRhpC5",
    "BnVi3nF2u27Lrcy9HNFywj3sefG616jdXvgMJNRpWfwV",
]
SETS = {
    "mainnet": (MAINNET_PROGRAMS, MAINNET_ACCOUNTS),
    "perena": (PERENA_PROGRAMS, PERENA_ACCOUNTS),
    "jupusd": ({}, JUPUSD_ACCOUNTS),
}
FIXTURES = os.path.join(os.path.dirname(__file__), "..", "tests", "fixtures")
B58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"

def b58decode(s: str) -> bytes:
    n = 0
    for c in s:
        n = n * 58 + B58.index(c)
    raw = n.to_bytes((n.bit_length() + 7) // 8, "big")
    return b"\0" * (len(s) - len(s.lstrip("1"))) + raw

def trim_elf(elf: bytes) -> bytes:
    assert elf[:4] == b"\x7fELF", "not an ELF"
    (shoff,) = struct.unpack_from("<Q", elf, 0x28)
    shentsize, shnum = struct.unpack_from("<HH", elf, 0x3A)
    end = shoff + shentsize * shnum
    for i in range(shnum):
        off = shoff + i * shentsize
        (sh_type,) = struct.unpack_from("<I", elf, off + 4)
        sh_offset, sh_size = struct.unpack_from("<QQ", elf, off + 0x18)
        if sh_type != 8:
            end = max(end, sh_offset + sh_size)
    return elf[:end]

def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--rpc", default="https://api.mainnet-beta.solana.com")
    parser.add_argument("--set", default="mainnet", choices=sorted(SETS))
    args = parser.parse_args()
    rpc = args.rpc
    programs, accounts = SETS[args.set]
    out = os.path.join(FIXTURES, args.set)
    os.makedirs(out, exist_ok=True)

    with tempfile.TemporaryDirectory() as tmp:
        for name, program_id in programs.items():
            dumped = os.path.join(tmp, f"{name}.so")
            subprocess.run(["solana", "program", "dump", "-u", rpc, program_id, dumped], check=True, capture_output=True)
            with open(dumped, "rb") as f:
                elf = trim_elf(f.read())
            with open(os.path.join(out, f"{name}.so.gz"), "wb") as f:
                f.write(gzip.compress(elf, 9, mtime=0))
            print(f"{name}.so.gz: {len(elf)} bytes of ELF")

    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "getMultipleAccounts", "params": [accounts, {"encoding": "base64"}]})
    request = urllib.request.Request(rpc, body.encode(), {"Content-Type": "application/json"})
    result = json.load(urllib.request.urlopen(request))["result"]
    for key, account in zip(accounts, result["value"]):
        if account is None:
            raise SystemExit(f"{key} not found")
        data = base64.b64decode(account["data"][0])
        blob = b58decode(account["owner"]) + struct.pack("<Q", account["lamports"]) + bytes([account["executable"]]) + data
        with open(os.path.join(out, f"{key}.acct"), "wb") as f:
            f.write(blob)
    slot = result["context"]["slot"]
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "getBlockTime", "params": [slot]})
    block_time = json.load(urllib.request.urlopen(urllib.request.Request(rpc, body.encode(), {"Content-Type": "application/json"})))["result"]
    with open(os.path.join(out, "snapshot.rs"), "w") as f:
        f.write("// Generated by scripts/dump-mainnet-fixtures.py: block time of the slot the accounts were read at.\n")
        f.write(f"pub const SNAPSHOT_SLOT: u64 = {slot};\n")
        f.write(f"pub const SNAPSHOT_UNIX_TIMESTAMP: i64 = {block_time or int(time.time())};\n")
    print(f"{len(accounts)} {args.set} accounts at slot {slot} (block time {block_time})")

if __name__ == "__main__":
    main()
