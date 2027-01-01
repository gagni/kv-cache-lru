"""Times the storages of SGLang's HiCache on the pages of one context, as its controller calls them: speed.py [STORAGE...]. Needs
SGLang, and the program that KV_CACHE_LRU names. What they write goes to TMPDIR and is deleted."""

import hashlib
import os
import statistics
import sys
import tempfile
import time
from collections.abc import Callable
from pathlib import Path

import torch
from kit import Daemon, fill
from kv_cache_lru import hicache
from sglang.srt.mem_cache.hicache_storage import HiCacheStorage, HiCacheStorageConfig, HiCacheStorageExtraInfo
from sglang.srt.mem_cache.memory_pool import MHATokenToKVPool
from sglang.srt.mem_cache.pool_host.mha import MHATokenToKVPoolHost
from sglang.srt.mem_cache.storage import StorageBackendFactory

PAGE, BATCH, TIMES = 64, 128, 5
# layers, heads, numbers of a head, pages
MODELS = {'Muse Glimmer 1.5 30B': (13, 2, 128, 256), 'Qwen4 35B-A3B': (8, 2, 256, 256), 'small pages': (1, 1, 2, 1563)}


def memory(layers: int, heads: int, numbers: int, pages: int) -> MHATokenToKVPoolHost:
    pool = MHATokenToKVPool(PAGE * pages, PAGE, torch.bfloat16, heads, numbers, layers, device='cpu', enable_memory_saver=False)
    return MHATokenToKVPoolHost(
        buffer_info=pool.get_device_pool_infos()[0].buffer_info, host_to_device_ratio=1.01, host_size=0, page_size=PAGE,
        layout='page_first_direct', pin_memory=False, device='cpu', device_capacity_tokens=PAGE * pages, start_layer=0,
        end_layer=layers, write_back_staging=pool.hicache_write_back_staging,
    )


class Storage:
    """One storage of SGLang, with its files in a folder."""

    def __init__(self, name: str, host: MHATokenToKVPoolHost, folder: str):
        kind, _, threads = name.partition(':')
        self.host, self.folder, self.daemon = host, Path(folder), None
        extra = {'file_storage_path': folder, 'read_workers': int(threads or 1)}
        if kind == 'kv-cache-lru':
            self.daemon = Daemon(ram='2GiB')
            self.folder = self.daemon.folder
            extra = {
                'backend_name': kind, 'module_path': 'kv_cache_lru.hicache', 'class_name': 'KvCacheLru', 'interface_v1': 1,
                'socket': self.daemon.socket, 'tokens_per_second': 1_000, 'readers': int(threads or 4),
            }
        config = HiCacheStorageConfig(
            tp_rank=0, tp_size=1, pp_rank=0, pp_size=1, attn_cp_rank=0, attn_cp_size=1, is_mla_model=False,
            enable_storage_metrics=False, is_page_first_layout=True, model_name='model-dtype_bfloat16', extra_config=extra,
        )
        self.zero_copy = kind != 'file'
        self.storage: HiCacheStorage = StorageBackendFactory.create_backend('dynamic' if self.daemon else kind, config, host)
        self.storage.register_mem_pool_host(host)

    def write(self, keys: list[str]) -> None:
        for start, batch, places in self._batches(keys):
            if self.zero_copy:
                done = all(self.storage.batch_set_v1(batch, places, HiCacheStorageExtraInfo(prefix_keys=keys[:start])))
            else:
                done = self.storage.batch_set(batch, [self.host.get_data_page(int(place)) for place in places[::PAGE]])
            assert done

    def find(self, keys: list[str]) -> int:
        return self.storage.batch_exists(keys, HiCacheStorageExtraInfo(prefix_keys=[]))

    def read(self, keys: list[str]) -> None:
        assert self.find(keys) == len(keys)
        for start, batch, places in self._batches(keys):
            if self.zero_copy:
                assert all(self.storage.batch_get_v1(batch, places, HiCacheStorageExtraInfo(prefix_keys=keys[:start])))
                continue
            pages = [self.host.get_dummy_flat_data_page() for _ in batch]
            for place, page in zip(places[::PAGE], self.storage.batch_get(batch, pages), strict=True):
                self.host.set_from_flat_data_page(int(place), page)

    def _batches(self, keys: list[str]) -> list[tuple[int, list[str], torch.Tensor]]:
        starts = range(0, len(keys), BATCH)
        ends = [min(start + BATCH, len(keys)) for start in starts]
        return [(start, keys[start:end], torch.arange(start * PAGE, end * PAGE)) for start, end in zip(starts, ends)]

    def cool(self) -> None:
        """Nothing of it stays in memory."""
        if self.daemon:
            self.daemon.stop()
        for path in self.folder.rglob('*'):
            if path.is_file():
                with path.open('rb') as file:
                    os.fsync(file.fileno())
                    os.posix_fadvise(file.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        if self.daemon:
            self.daemon.start()

    def close(self) -> None:
        self.storage.close()
        if self.daemon:
            self.daemon.delete()


def timed(action: Callable[[], object], before: Callable[[], object] = lambda: None, times: int = TIMES) -> float:
    """The median time, in ms."""
    found = []
    for _ in range(times):
        before()
        start = time.perf_counter()
        action()
        found.append((time.perf_counter() - start) * 1e3)
    return statistics.median(found)


def main(names: list[str]) -> None:
    for model, shape in MODELS.items():
        host, pages = memory(*shape), shape[-1]
        fill(host, 1)
        megabytes = pages * host.get_data_page(0).nbytes / 1e6
        keys, others = ([hashlib.sha256(f'{kind} {page}'.encode()).hexdigest() for page in range(pages)] for kind in 'ab')
        print(f'{model}: {pages} pages, {pages * PAGE} tokens, {megabytes:.0f} MB', flush=True)
        for name in names:
            with tempfile.TemporaryDirectory() as folder:
                storage = Storage(name, host, folder)
                written = timed(lambda: storage.write(keys), times=1)
                found, absent = timed(lambda: storage.find(keys)), timed(lambda: storage.find(others))
                warm, cold = timed(lambda: storage.read(keys)), timed(lambda: storage.read(keys), storage.cool)
                print(f'  {name}: write {written:.0f} ms, look up {found:.2f} ms (absent {absent:.2f}), read {warm:.0f} ms from memory, '
                      f'{cold:.0f} ms from the disk ({megabytes / cold:.1f} GB/s)', flush=True)
                storage.close()


if __name__ == '__main__':
    main(sys.argv[1:] or ['file', 'fast_file:1', 'fast_file:4', 'kv-cache-lru:4'])
