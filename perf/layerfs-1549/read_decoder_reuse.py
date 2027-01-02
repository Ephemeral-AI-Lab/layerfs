"""Run with two release layerfs binaries, optionally followed by their commits.

Use distinct files in successive bursts so the kernel does not satisfy the
second burst from the first burst's file pages. One reader is the control.
"""

import sys
from concurrent.futures import ThreadPoolExecutor
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from threading import Barrier

HERE = Path(__file__).resolve().parent
ROUNDS = 8


def payload(index):
    return (f"sample {index:04d} ".encode() * 350)[:4000]


def setup(data, size):
    for index in range(size * ROUNDS):
        (data / f"f{index}.txt").write_bytes(payload(index))


def step(layerfs, mount, size):
    ready = Barrier(size, timeout=10)

    def read(index):
        ready.wait()
        return (mount / f"f{index}.txt").read_bytes()

    with ThreadPoolExecutor(max_workers=size) as pool:
        results = []
        for start in range(0, size * ROUNDS, size):
            results.extend(pool.map(read, range(start, start + size)))
        return results


if __name__ == "__main__":
    spec = spec_from_file_location("read_case", HERE.parent / "example" / "read_small_files.py")
    case = module_from_spec(spec)
    spec.loader.exec_module(case)
    case.HERE = HERE
    case.CASE = "read_decoder_reuse"
    case.ITEM = "reader"
    case.SIZES = {"small": 2, "large": 20, "opposite": 1}
    case.setup = setup
    case.step = step
    case.main(sys.argv[1:])
