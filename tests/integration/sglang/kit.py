"""What the tests share: a kv-cache-lru of their own, from the program that KV_CACHE_LRU names, and pools full of random bytes."""

import os
import shutil
import subprocess
import tempfile
import time
import unittest
from collections.abc import Iterable
from pathlib import Path

import torch
from kv_cache_lru import Client
from sglang.srt.mem_cache.pool_host import HostKVCache

_SETTINGS = '''
dir = "{folder}/data"
socket = "{folder}/kv.sock"
metrics = ""
[ram]
max = "{ram}"
[disk]
max = "4GiB"
min_free = "0B"
min_tokens = {min_tokens}
min_gain = 0.0
'''


class Daemon:
    def __init__(self, min_tokens: int = 0, ram: str = '512MiB'):
        self.folder = Path(tempfile.mkdtemp(prefix='kv-cache-lru-'))
        self.socket = str(self.folder / 'kv.sock')
        (self.folder / 'settings.toml').write_text(_SETTINGS.format(folder=self.folder, min_tokens=min_tokens, ram=ram))
        self.start()

    def start(self) -> None:
        program = [os.environ['KV_CACHE_LRU'], 'serve', str(self.folder / 'settings.toml')]
        with (self.folder / 'log').open('a') as log:
            self._process = subprocess.Popen(program, stderr=log)
        client, deadline = Client(self.socket), time.monotonic() + 20
        while not client.forget('nobody'):
            assert time.monotonic() < deadline, (self.folder / 'log').read_text()
            time.sleep(0.02)

    def stop(self) -> None:
        """As a server stops it: what is in RAM goes to the disk first."""
        self._process.terminate()
        assert self._process.wait(30) == 0

    def restart(self) -> None:
        self.stop()
        self.start()

    def delete(self) -> None:
        self._process.kill()
        self._process.wait()
        shutil.rmtree(self.folder)


class DaemonTestCase(unittest.TestCase):
    # shorter contexts are not kept on disk
    min_tokens = 0

    def setUp(self) -> None:
        super().setUp()
        self.daemon = Daemon(self.min_tokens)
        self.addCleanup(self.daemon.delete)


def fill(host: HostKVCache, seed: int) -> None:
    """Other bytes in every page."""
    noise, page = torch.Generator().manual_seed(seed), host.get_data_page(0, flat=True)
    for number in range(host.page_num):
        other = torch.randint(256, (page.nbytes,), dtype=torch.uint8, generator=noise)
        host.set_from_flat_data_page(number * host.page_size, other.view(page.dtype))


def content(host: HostKVCache, pages: Iterable[int]) -> list[torch.Tensor]:
    return [host.get_data_page(page * host.page_size, flat=True).view(torch.uint8).clone() for page in pages]


def same(ours: list[torch.Tensor], theirs: list[torch.Tensor]) -> bool:
    return len(ours) == len(theirs) and all(torch.equal(one, other) for one, other in zip(ours, theirs))
