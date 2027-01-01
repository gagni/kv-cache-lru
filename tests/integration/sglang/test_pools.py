"""KvCacheLru with the pools of SGLang, on a processor: every byte comes back, and the answers follow the rules of SGLang."""

import hashlib
import time
from collections.abc import Iterable
from unittest import main, mock

import torch
from kit import DaemonTestCase, content, fill, same
from kv_cache_lru.hicache import KvCacheLru
from sglang.srt.mem_cache.device_pool_info import MambaStateBufferInfo
from sglang.srt.mem_cache.hicache_storage import (
    HiCacheStorageConfig,
    HiCacheStorageExtraInfo,
    PoolHitPolicy,
    PoolName,
    PoolTransfer,
)
from sglang.srt.mem_cache.memory_pool import MHATokenToKVPool
from sglang.srt.mem_cache.pool_host import HostKVCache
from sglang.srt.mem_cache.pool_host.mamba import MambaPoolHost
from sglang.srt.mem_cache.pool_host.mha import MHATokenToKVPoolHost

PAGE, PAGES = 16, 40


def attention(layout: str) -> MHATokenToKVPoolHost:
    pool = MHATokenToKVPool(PAGE * PAGES, PAGE, torch.bfloat16, 4, 32, 6, device='cpu', enable_memory_saver=False)
    return MHATokenToKVPoolHost(
        buffer_info=pool.get_device_pool_infos()[0].buffer_info, host_to_device_ratio=1.5, host_size=0, page_size=PAGE,
        layout=layout, pin_memory=False, device='cpu', device_capacity_tokens=PAGE * PAGES, start_layer=0, end_layer=6,
        write_back_staging=pool.hicache_write_back_staging,
    )


def states(beside: bool) -> MambaPoolHost:
    """The state of linear attention after a page, with others beside it as Qwen4 has."""
    more = (torch.zeros(PAGES, 7, 5), torch.zeros(PAGES, 3, dtype=torch.int64)) if beside else ()
    info = MambaStateBufferInfo(
        temporal=torch.zeros(3, PAGES, 4, 8), conv=(torch.zeros(3, PAGES, 6, dtype=torch.bfloat16),), extra_checkpoint_buffers=more
    )
    return MambaPoolHost(
        info, host_to_device_ratio=1.5, host_size=0, device_capacity=PAGES, layout='page_first', pin_memory=False, device='cpu'
    )


def names(pages: range, context: str = 'a') -> list[str]:
    return [hashlib.sha256(f'{context}{page}'.encode()).hexdigest() for page in pages]


def places(host: HostKVCache, pages: Iterable[int]) -> torch.Tensor:
    return torch.cat([torch.arange(page * host.page_size, (page + 1) * host.page_size) for page in pages])


def after(pages: range, context: str = 'a') -> HiCacheStorageExtraInfo:
    return HiCacheStorageExtraInfo(prefix_keys=names(range(pages.start), context))


class StorageTestCase(DaemonTestCase):
    def storage(self, *pools: tuple[str, HostKVCache], **options: object) -> KvCacheLru:
        extra = {'interface_v1': 1, 'socket': self.daemon.socket, 'tokens_per_second': 20, **options.pop('extra', {})}
        fields = dict(
            tp_rank=0, tp_size=1, pp_rank=0, pp_size=1, attn_cp_rank=0, attn_cp_size=1, is_mla_model=False,
            enable_storage_metrics=False, is_page_first_layout=True, model_name='someone/model-dtype_bfloat16',
        )
        storage = KvCacheLru(HiCacheStorageConfig(**{**fields, **options}, extra_config=extra), {})
        self.addCleanup(storage.close)
        for name, host in pools:
            if name == PoolName.KV:
                storage.register_mem_pool_host(host)
            else:
                storage.register_mem_host_pool_v2(host, name)
        return storage

    def keep(self, storage: KvCacheLru, host: HostKVCache, pages: range, context: str = 'a') -> list[bool]:
        return storage.batch_set_v1(names(pages, context), places(host, pages), after(pages, context))


class Pools(StorageTestCase):
    def test_attention_comes_back_in_every_layout(self):
        for layout in ('layer_first', 'page_first', 'page_first_direct'):
            with self.subTest(layout):
                host = attention(layout)
                storage = self.storage((PoolName.KV, host))
                fill(host, 1)
                expected = content(host, range(20))
                self.assertEqual(self.keep(storage, host, range(8)), [True] * 8)
                self.assertEqual(self.keep(storage, host, range(8, 20)), [True] * 12)
                self.assertEqual(storage.batch_exists(names(range(30))), 20)
                # other places than those they came from, in another order
                fill(host, 2)
                there = [39 - 2 * page for page in range(20)]
                untouched = [page for page in range(PAGES) if page not in there]
                before = content(host, untouched)
                self.assertEqual(storage.batch_get_v1(names(range(20)), places(host, there)), [True] * 20)
                self.assertTrue(same(content(host, there), expected))
                self.assertTrue(same(content(host, untouched), before))

    def test_states_come_back_with_those_beside_them(self):
        for beside in (False, True):
            with self.subTest(beside=beside):
                attention_host, host = attention('page_first_direct'), states(beside)
                storage = self.storage((PoolName.KV, attention_host), (PoolName.MAMBA, host))
                fill(host, 3)
                expected = content(host, [5])
                written = PoolTransfer(
                    name=PoolName.MAMBA, keys=names(range(5, 6)), host_indices=places(host, [5]),
                    hit_policy=PoolHitPolicy.TRAILING_PAGES,
                )
                self.assertEqual(storage.batch_set_v2([written], after(range(5, 6))), {'mamba': [True]})
                fill(host, 4)
                read = PoolTransfer(name=PoolName.MAMBA, keys=names(range(5, 6)), host_indices=places(host, [30]))
                self.assertEqual(storage.batch_get_v2([read]), {'mamba': [True]})
                self.assertTrue(same(content(host, [30]), expected))

    def test_a_context_comes_back_as_far_as_every_pool_allows(self):
        host, state = attention('page_first_direct'), states(True)
        storage = self.storage((PoolName.KV, host), (PoolName.MAMBA, state))
        self.keep(storage, host, range(20))
        for page in (4, 11, 25):
            storage.batch_set_v2(
                [PoolTransfer(PoolName.MAMBA, host_indices=places(state, [page]), keys=names(range(page, page + 1)),
                              hit_policy=PoolHitPolicy.TRAILING_PAGES)], after(range(page, page + 1)))

        def ask(count: int, *policies: PoolTransfer) -> tuple[int, dict, list[int]]:
            found = storage.batch_exists_v2(names(range(count)), list(policies))
            return found.kv_hit_pages, found.extra_pool_hit_pages, found.restorable_prefix_pages

        last = PoolTransfer(PoolName.MAMBA, keys=names(range(1)), hit_policy=PoolHitPolicy.TRAILING_PAGES)
        self.assertEqual(ask(30), (20, {'kv': 20}, list(range(1, 21))))
        self.assertEqual(ask(30, last), (12, {'kv': 20, 'mamba': 12}, [5, 12]))
        self.assertEqual(ask(9, last), (5, {'kv': 9, 'mamba': 5}, [5]))
        self.assertEqual(ask(3, last), (0, {'kv': 3}, []))
        every = PoolTransfer(PoolName.MAMBA, hit_policy=PoolHitPolicy.ALL_PAGES)
        self.assertEqual(ask(30, every), (0, {'kv': 20}, []))
        two = PoolTransfer(PoolName.MAMBA, keys=names(range(2)), hit_policy=PoolHitPolicy.TRAILING_PAGES)
        self.assertEqual(ask(30, two)[0], 0)
        storage.batch_set_v2(
            [PoolTransfer(PoolName.MAMBA, host_indices=places(state, [10]), keys=names(range(10, 11)))], after(range(10, 11)))
        self.assertEqual(ask(30, two), (12, {'kv': 20, 'mamba': 12}, [12]))

    def test_a_page_that_is_missing_is_said(self):
        host = attention('page_first_direct')
        storage = self.storage((PoolName.KV, host))
        self.keep(storage, host, range(4))
        self.keep(storage, host, range(6, 9))
        self.assertEqual(storage.batch_exists(names(range(9))), 4)
        self.assertEqual(storage.batch_get_v1(names(range(9)), places(host, range(9))), [True] * 4 + [False] * 2 + [True] * 3)
        self.assertEqual(storage.batch_exists(names(range(6, 9)), after(range(6, 9))), 3)
        # and what fills the hole is written alone
        self.assertEqual(self.keep(storage, host, range(9)), [True] * 9)
        self.assertEqual(storage.batch_exists(names(range(9))), 9)
        # a content can leave between the look-up and the read
        with mock.patch.object(storage._client, 'read', return_value=False):
            self.assertEqual(storage.batch_get_v1(names(range(9)), places(host, range(9))), [False] * 9)

    def test_places_that_do_not_fit_the_pages_are_refused(self):
        host = attention('page_first_direct')
        storage = self.storage((PoolName.KV, host))
        for given in (places(host, range(3)), None):
            self.assertEqual(storage.batch_set_v1(names(range(4)), given, after(range(4))), [False] * 4)
        self.keep(storage, host, range(4))
        self.assertEqual(storage.batch_get_v1(names(range(4)), places(host, range(5))), [False] * 4)

    def test_what_is_faster_to_read_again_is_not_worth_it(self):
        host = attention('page_first_direct')
        quick = self.storage((PoolName.KV, host), extra={'tokens_per_second': 1e12})
        self.keep(quick, host, range(20))
        # what is in RAM always is
        self.assertEqual(quick.batch_exists(names(range(20))), 20)
        self.daemon.restart()
        self.assertEqual(quick.batch_exists(names(range(20))), 0)
        self.assertEqual(self.storage((PoolName.KV, host)).batch_exists(names(range(20))), 20)

    def test_models_ranks_and_tags_are_apart(self):
        host = attention('page_first_direct')
        self.keep(self.storage((PoolName.KV, host)), host, range(4))
        for other in (
            {'model_name': 'someone/other-dtype_bfloat16'}, {'model_name': 'someone/model-dtype_float16'},
            {'tp_size': 2}, {'tp_size': 2, 'tp_rank': 1}, {'pp_size': 2}, {'attn_cp_size': 2}, {'extra': {'tag': 'tuned'}},
        ):
            with self.subTest(other):
                self.assertEqual(self.storage((PoolName.KV, host), **other).batch_exists(names(range(4))), 0)
        self.assertEqual(self.storage((PoolName.KV, attention('page_first'))).batch_exists(names(range(4))), 0)
        self.assertEqual(self.storage((PoolName.KV, host)).batch_exists(names(range(4))), 4)

    def test_two_pools_of_one_shape_are_apart(self):
        ours, drafts = attention('page_first_direct'), attention('page_first_direct')
        storage = self.storage((PoolName.KV, ours), (PoolName.DRAFT, drafts))
        fill(ours, 7)
        fill(drafts, 8)
        expected = content(ours, range(4)), content(drafts, range(4))
        transfers = [PoolTransfer(name, host_indices=places(ours, range(4)), keys=names(range(4))) for name in ('kv', 'draft')]
        self.assertEqual(storage.batch_set_v2(transfers, after(range(4))), {'kv': [True] * 4, 'draft': [True] * 4})
        fill(ours, 9)
        fill(drafts, 9)
        self.assertEqual(storage.batch_get_v2(transfers), {'kv': [True] * 4, 'draft': [True] * 4})
        self.assertTrue(same(content(ours, range(4)), expected[0]))
        self.assertTrue(same(content(drafts, range(4)), expected[1]))

    def test_ranks_that_hold_the_same_bytes_share_them(self):
        host = attention('page_first_direct')
        first, second = (
            self.storage((PoolName.KV, host), is_mla_model=True, tp_size=2, tp_rank=rank) for rank in range(2)
        )
        self.keep(first, host, range(4))
        self.assertEqual(second.batch_exists(names(range(4))), 4)
        with self.assertRaisesRegex(ValueError, 'each rank has its own'):
            second.register_mem_host_pool_v2(states(False), PoolName.MAMBA)

    def test_a_restart_loses_nothing(self):
        host, state = attention('page_first_direct'), states(True)
        storage = self.storage((PoolName.KV, host), (PoolName.MAMBA, state))
        fill(host, 5)
        expected = content(host, range(20))
        self.keep(storage, host, range(20))
        self.daemon.restart()
        fill(host, 6)
        self.assertEqual(storage.batch_exists(names(range(20))), 20)
        self.assertEqual(storage.batch_get_v1(names(range(20)), places(host, range(20))), [True] * 20)
        self.assertTrue(same(content(host, range(20)), expected))

    def test_clear_deletes_every_pool_of_this_model_alone(self):
        host, state = attention('page_first_direct'), states(True)
        ours = self.storage((PoolName.KV, host), (PoolName.MAMBA, state))
        other = self.storage((PoolName.KV, host), model_name='someone/other')
        for storage in (ours, other):
            self.keep(storage, host, range(4))
        last = PoolTransfer(PoolName.MAMBA, host_indices=places(state, [3]), keys=names(range(3, 4)))
        ours.batch_set_v2([last], after(range(3, 4)))
        self.assertTrue(ours.clear())
        self.assertEqual(ours.batch_exists(names(range(4))), 0)
        self.assertEqual(ours.batch_get_v2([last]), {'mamba': [False]})
        self.assertEqual(other.batch_exists(names(range(4))), 4)

    def test_sglang_goes_on_without_the_daemon(self):
        host = attention('page_first_direct')
        storage = self.storage((PoolName.KV, host))
        self.keep(storage, host, range(4))
        self.daemon.stop()
        start = time.monotonic()
        self.assertEqual(storage.batch_exists(names(range(4))), 0)
        self.assertEqual(storage.batch_get_v1(names(range(4)), places(host, range(4))), [False] * 4)
        self.assertEqual(self.keep(storage, host, range(4)), [False] * 4)
        self.assertLess(time.monotonic() - start, 1)
        self.daemon.start()
        self.assertEqual(storage.batch_exists(names(range(4))), 4)

    def test_settings_that_cannot_work_are_refused(self):
        with self.assertRaisesRegex(ValueError, 'interface_v1'):
            self.storage(extra={'interface_v1': 0})
        with self.assertRaisesRegex(ValueError, 'tokens_per_second'):
            self.storage(extra={'tokens_per_second': 0})


class LongContexts(StorageTestCase):
    min_tokens = 32 * PAGE

    def test_the_turns_of_a_long_context_are_kept_on_disk_though_each_is_short(self):
        host = attention('page_first_direct')
        storage = self.storage((PoolName.KV, host))
        for turn in (range(20), range(20, 34)):
            self.keep(storage, host, turn, 'long')
        self.keep(storage, host, range(20), 'short')
        self.daemon.restart()
        self.assertEqual(storage.batch_exists(names(range(34), 'long')), 34)
        self.assertEqual(storage.batch_exists(names(range(20), 'short')), 0)


if __name__ == '__main__':
    main()
