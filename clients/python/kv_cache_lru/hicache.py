"""The storage of SGLang's HiCache in kv-cache-lru: RAM, disk and S3 under one policy, with the other engines. The flags are in
README.md, under "SGLang".

SGLang cuts a context in pages and names each one by a digest of its tokens and of all those before. It keeps several pools: the
attention's (`kv`), and those that follow it, either page by page or by their last pages alone (the state of linear attention, a
sliding window). Pages that follow each other are kept as one content, and a page is copied straight between that content and
the memory of SGLang.
"""

from __future__ import annotations

import ctypes
import logging
from collections.abc import Callable, Sequence
from concurrent.futures import ThreadPoolExecutor
from functools import partial
from typing import TYPE_CHECKING, Any, NamedTuple, Optional

import torch
from sglang.srt.mem_cache.hicache_storage import (
    HiCacheStorage,
    HiCacheStorageConfig,
    HiCacheStorageExtraInfo,
    PoolHitPolicy,
    PoolName,
    PoolTransfer,
    PoolTransferResult,
)
from sglang.version import __version__

from kv_cache_lru.client import DIGEST, Client, Place

if TYPE_CHECKING:
    from sglang.srt.mem_cache.pool_host import HostKVCache

logger = logging.getLogger(__name__)

# bytes of a content, at most: what is loaded at once, and what leaves at once
RUN = 64 << 20
# where a page is a few blocks of memory, always in the same order
_DIRECT_LAYOUTS = ('page_first', 'page_first_direct')


class _Pool(NamedTuple):
    host: HostKVCache
    space: str
    page_bytes: int
    # the numbers of a page: how many, and of which type
    numbers: int
    dtype: torch.dtype
    direct: bool


class _Page(NamedTuple):
    """The memory of a page, and what to do once it is filled."""

    buffers: Sequence[memoryview]
    filled: Callable[[], None]


class KvCacheLru(HiCacheStorage):
    """Options, in SGLang's extra config: `socket`; `tokens_per_second`, how fast this model reads, which decides what is worth
    a place on disk or S3, and a load from there; `keep`, seconds for which what is used is guaranteed; `tag`, for what else
    changes the bytes of a page (the weights, when their name stays); `readers`, threads that copy pages."""

    def __init__(self, storage_config: HiCacheStorageConfig, options: Optional[dict[str, Any]] = None):
        extra = {**(storage_config.extra_config or {}), **(options or {})}
        if not extra.get('interface_v1'):
            raise ValueError('kv-cache-lru needs "interface_v1": 1 in --hicache-storage-backend-extra-config')
        self._speed = float(extra.get('tokens_per_second', 5_000))
        if self._speed <= 0:
            raise ValueError(f'tokens_per_second must be more than 0, not {self._speed}')
        self._keep = extra.get('keep')
        self._client = Client(extra.get('socket', '/run/kv-cache-lru/kv.sock'))
        self._readers = ThreadPoolExecutor(int(extra.get('readers', 4)), 'kv-cache-lru')
        self._pools: dict[str, _Pool] = {}
        self._warned = False
        # ranks that hold the same bytes share them, and only one of them writes
        self._shared_by_ranks = storage_config.is_rank_replicated and storage_config.tp_size > 1
        rank = 0 if storage_config.is_rank_replicated else storage_config.tp_rank
        # SGLang adds the type of the numbers to the name of the model, which comes first and alone
        model, _, dtype = (storage_config.model_name or 'model').partition('-dtype_')
        self._space = '/'.join((
            model.strip('/').replace('/', '-'), f'sglang {__version__}', str(extra.get('tag', '')), dtype,
            f'tp {rank} of {storage_config.tp_size}', f'pp {storage_config.pp_rank} of {storage_config.pp_size}',
            f'cp {storage_config.attn_cp_rank} of {storage_config.attn_cp_size}',
        ))

    def register_mem_pool_host(self, mem_pool_host: HostKVCache) -> None:
        super().register_mem_pool_host(mem_pool_host)
        self.register_mem_host_pool_v2(mem_pool_host, PoolName.KV)

    def register_mem_host_pool_v2(self, host_pool: HostKVCache, host_pool_name: str) -> None:
        name = str(host_pool_name)
        page = host_pool.get_data_page(0, flat=True)
        if page.nbytes == 0:
            raise ValueError(f'kv-cache-lru cannot keep the pool {name}: its pages have no bytes of their own')
        if self._shared_by_ranks and name != PoolName.KV and _differs_by_rank(host_pool, name):
            raise ValueError(f'kv-cache-lru cannot keep the pool {name}: each rank has its own, beside attention they share')
        super().register_mem_host_pool_v2(host_pool, host_pool_name)
        kind = f'{host_pool.layout}, pages of {host_pool.page_size}, {host_pool.dtype}, {page.nbytes} bytes'
        direct = _is_direct(host_pool, page.nbytes)
        pool = _Pool(host_pool, f'{self._space}/{name}/{kind}', page.nbytes, page.numel(), page.dtype, direct)
        self._pools[name] = pool
        logger.info('kv-cache-lru keeps the pool %s, %s', pool.space, 'in place' if pool.direct else 'by copies')

    # ----- what is there

    def exists(self, key: str) -> bool:
        return self.batch_exists([key]) == 1

    def batch_exists(self, keys: list[str], extra_info: Optional[HiCacheStorageExtraInfo] = None) -> int:
        return self._use_chain(_digests(keys), _before(extra_info))

    def batch_exists_v2(
        self,
        keys: list[str],
        pool_transfers: Optional[list[PoolTransfer]] = None,
        extra_info: Optional[HiCacheStorageExtraInfo] = None,
    ) -> PoolTransferResult:
        """How far this context can be taken back: every pool must have what it needs there."""
        chain, before = _digests(keys), _before(extra_info)
        found = self._client.find_pages(self._pools[PoolName.KV].space, chain, before, **self._reading())
        there = _without_hole(found.places)
        ends = {PoolName.KV.value: there} if there else {}
        good = set(range(1, found.worth + 1))
        windows = {}
        for transfer in pool_transfers or []:
            window = _window(transfer)
            lengths = self._lengths(transfer.name, chain[:there * DIGEST], window)
            if lengths:
                ends[transfer.name] = max(lengths)
            good &= lengths
            windows[transfer.name] = window
        longest = max(good, default=0)
        if longest:
            self._use_chain(chain[:longest * DIGEST], before)
            for name, window in windows.items():
                first = 0 if window is None else max(0, longest - window)
                pages = chain[first * DIGEST:longest * DIGEST]
                self._client.find_pages(self._pools[name].space, pages, keep=self._keep, use=True, bring=True)
        return PoolTransferResult(longest, ends, sorted(good))

    def _lengths(self, name: str, chain: bytes, window: Optional[int]) -> set[int]:
        """How many pages a context can have for this pool to give it back: no hole in its last `window` ones, or in all."""
        places = self._client.find_pages(self._pools[name].space, chain).places
        if window is None:
            return set(range(1, _without_hole(places) + 1))
        lengths, row = set(), 0
        for length, place in enumerate(places, 1):
            row = row + 1 if place else 0
            if row >= min(window, length):
                lengths.add(length)
        return lengths

    def _use_chain(self, chain: bytes, before: bytes) -> int:
        """Pages of attention that are faster to load than to read again; they start to come."""
        space = self._pools[PoolName.KV].space
        return self._client.find_pages(space, chain, before, **self._reading(), keep=self._keep, use=True, bring=True).worth

    def _reading(self) -> dict[str, float]:
        return {'page_tokens': self.mem_pool_host.page_size, 'tokens_per_second': self._speed}

    # ----- from the daemon to the memory of SGLang

    def batch_get_v1(
        self, keys: list[str], host_indices: torch.Tensor, extra_info: Optional[HiCacheStorageExtraInfo] = None
    ) -> list[bool]:
        return self._load(PoolName.KV, keys, host_indices)

    def batch_get_v2(
        self, transfers: list[PoolTransfer], extra_info: Optional[HiCacheStorageExtraInfo] = None
    ) -> dict[str, list[bool]]:
        return {transfer.name: self._load(transfer.name, transfer.keys or [], transfer.host_indices) for transfer in transfers}

    def _load(self, name: str, keys: list[str], indices: Optional[torch.Tensor]) -> list[bool]:
        pool = self._pools[name]
        if not _fits(pool, keys, indices):
            return [False] * len(keys)
        memory = _memory(pool, indices, len(keys))
        found = self._client.find_pages(pool.space, _digests(keys), bring=True)
        contents: dict[str, list[tuple[int, int]]] = {}
        for number, place in enumerate(found.places):
            if place is not None:
                contents.setdefault(place.content, []).append((number, place.at))
        patience = 2.0 + 3.0 * found.wait

        def fill(content: str) -> bool:
            pages = [memory(number) for number, _ in contents[content]]
            parts = ((at, page.buffers) for (_, at), page in zip(contents[content], pages))
            if not self._client.read(content, parts, patience):
                return False
            for page in pages:
                page.filled()
            return True

        loaded = [False] * len(keys)
        for content, done in zip(contents, self._readers.map(fill, contents)):
            for number, _ in contents[content]:
                loaded[number] = done
        return loaded

    # ----- from the memory of SGLang to the daemon

    def batch_set_v1(
        self, keys: list[str], host_indices: torch.Tensor, extra_info: Optional[HiCacheStorageExtraInfo] = None
    ) -> list[bool]:
        return self._store(PoolName.KV, keys, host_indices, extra_info, window=None)

    def batch_set_v2(
        self, transfers: list[PoolTransfer], extra_info: Optional[HiCacheStorageExtraInfo] = None
    ) -> dict[str, list[bool]]:
        return {
            transfer.name: self._store(transfer.name, transfer.keys or [], transfer.host_indices, extra_info, _window(transfer))
            for transfer in transfers
        }

    def _store(
        self,
        name: str,
        keys: list[str],
        indices: Optional[torch.Tensor],
        extra_info: Optional[HiCacheStorageExtraInfo],
        window: Optional[int],
    ) -> list[bool]:
        pool = self._pools[name]
        if not _fits(pool, keys, indices):
            return [False] * len(keys)
        if not self._warned and (extra_info is None or extra_info.prefix_keys is None):
            self._warned = True
            logger.warning('set "hicache_storage_pass_prefix_keys": true: kv-cache-lru takes the turns of a context for short ones')
        digests, before, memory = _digests(keys), _before(extra_info), _memory(pool, indices, len(keys), written=True)
        page_tokens, most = self.mem_pool_host.page_size, max(1, RUN // pool.page_bytes)
        whole = (len(before) // DIGEST + len(keys)) * page_tokens
        kept = [place is not None for place in self._client.find_pages(pool.space, digests).places]
        start = 0
        while start < len(keys):
            end = start
            while end < len(keys) and end - start < most and not kept[end]:
                end += 1
            if end == start:
                start += 1
                continue
            # the last pages of a pool stand for all that is before them, and need none of the earlier ones
            tokens = whole if window else whole - (len(keys) - end) * page_tokens
            pages = [(digests[number * DIGEST:(number + 1) * DIGEST], memory(number).buffers) for number in range(start, end)]
            if not self._client.keep_pages(
                pool.space, pages, b'' if window else before + digests[:start * DIGEST], tokens=tokens, owner=self._space,
                read_seconds=(whole if window else (end - start) * page_tokens) / self._speed, keep=self._keep,
            ):
                break
            kept[start:end] = [True] * (end - start)
            start = end
        return kept

    # ----- the rest of the interface

    def clear(self) -> bool:
        """Deletes what this model keeps, of every pool."""
        return self._client.forget(self._space)

    def close(self) -> None:
        self._readers.shutdown()

    def get(self, key: str, target_location: Any = None, target_sizes: Any = None) -> Optional[torch.Tensor]:
        raise NotImplementedError('interface_v1 is the one in use')

    batch_get = set = batch_set = get


def _digests(keys: Sequence[str]) -> bytes:
    """SGLang's names are SHA-256 in hexadecimal; half of one is enough."""
    return bytes.fromhex(''.join(key[:2 * DIGEST] for key in keys))


def _before(extra_info: Optional[HiCacheStorageExtraInfo]) -> bytes:
    return _digests(extra_info.prefix_keys or []) if extra_info else b''


def _without_hole(places: Sequence[Optional[Place]]) -> int:
    return next((number for number, place in enumerate(places) if place is None), len(places))


def _window(transfer: PoolTransfer) -> Optional[int]:
    """How many of its last pages a pool needs; `None` for all."""
    if transfer.hit_policy == PoolHitPolicy.ALL_PAGES:
        return None
    if transfer.hit_policy == PoolHitPolicy.TRAILING_PAGES:
        return max(1, len(transfer.keys or []))
    raise ValueError(f'kv-cache-lru does not know the policy {transfer.hit_policy} of the pool {transfer.name}')


def _differs_by_rank(host: HostKVCache, name: str) -> bool:
    from sglang.srt.mem_cache.pool_host.mha import MHATokenToKVPoolHost

    return name == PoolName.MAMBA or isinstance(host, MHATokenToKVPoolHost)


def _is_direct(host: HostKVCache, page_bytes: int) -> bool:
    if host.layout not in _DIRECT_LAYOUTS:
        return False
    try:
        _, sizes = host.get_page_buffer_meta(torch.arange(host.page_size))
    except NotImplementedError:
        # states of linear attention with others beside them, as Qwen4 has
        return False
    return sum(sizes) == page_bytes


def _fits(pool: _Pool, keys: Sequence[str], indices: Optional[torch.Tensor]) -> bool:
    expected, given = len(keys) * pool.host.page_size, 0 if indices is None else indices.numel()
    if expected != given:
        logger.error('%s: %d places for %d pages, %d were expected', pool.space, given, len(keys), expected)
    return expected == given


def _memory(pool: _Pool, indices: torch.Tensor, count: int, written: bool = False) -> Callable[[int], _Page]:
    """The memory of each page: in place, or a copy that is made when it is asked for."""
    host = pool.host
    if pool.direct and count:
        starts, sizes = host.get_page_buffer_meta(indices)
        each = len(starts) // count
        blocks = [_block(int(start), int(size)) for start, size in zip(starts, sizes)]
        return lambda number: _Page(blocks[number * each:(number + 1) * each], _nothing)
    firsts = indices[::host.page_size].tolist()
    if written:
        return lambda number: _Page([_bytes(host.get_data_page(firsts[number], flat=True))], _nothing)

    def copy(number: int) -> _Page:
        page = torch.empty(pool.numbers, dtype=pool.dtype)
        return _Page([_bytes(page)], partial(host.set_from_flat_data_page, firsts[number], page))

    return copy


def _nothing() -> None:
    pass


def _block(start: int, size: int) -> memoryview:
    return memoryview((ctypes.c_ubyte * size).from_address(start)).cast('B')


def _bytes(page: torch.Tensor) -> memoryview:
    return memoryview(page.contiguous().view(torch.uint8).numpy()).cast('B')
