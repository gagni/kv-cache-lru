"""The whole cache of SGLang over KvCacheLru, on a processor: a server writes, the daemon restarts, another server reads."""

import json
from array import array
from collections import defaultdict
from unittest import enterModuleContext, main, mock

import torch
from kit import DaemonTestCase, content, fill, same
from sglang.srt.mem_cache.base_prefix_cache import CacheRequestHandle
from sglang.srt.mem_cache.ple_state_pool import NGramPool
from sglang.srt.mem_cache.pool_host import HostKVCache, common
from sglang.srt.mem_cache.pool_host.mamba import MambaPoolHost
from sglang.srt.mem_cache.pool_host.mha import MHATokenToKVPoolHost
from sglang.srt.mem_cache.unified_cache.component_type import ComponentType
from sglang.srt.runtime_context import get_parallel
from sglang.srt.server_args import ServerArgs, set_global_server_args_for_scheduler
from sglang.test.kits.unified_radix_cache import fixtures
from sglang.test.kits.unified_radix_cache.config import CacheConfig
from sglang.test.kits.unified_radix_cache.storage import UnifiedRadixCacheStorageFixtures

PAGE = 64
SIZES = {'page_size': PAGE, 'kv_size': 64 * PAGE, 'max_context_len': 64 * PAGE, 'num_layers': 6, 'full_attention_layer_ids': (1, 4)}
POOLS = {ComponentType.FULL: 'kv', ComponentType.SWA: 'swa', ComponentType.MAMBA: 'mamba'}


def setUpModule() -> None:
    """SGLang's own kit wants a card; what is tested here does not: no page comes from one, the memory of the host has random bytes."""
    enterModuleContext(mock.patch.object(fixtures, 'get_device', lambda: 'cpu'))
    enterModuleContext(mock.patch.multiple(common, _cuda_host_register=mock.DEFAULT, _cuda_host_unregister=mock.DEFAULT))
    for pool in (MHATokenToKVPoolHost, MambaPoolHost):
        enterModuleContext(mock.patch.object(pool, 'backup_from_device_all_layer'))


class Trees(UnifiedRadixCacheStorageFixtures):
    layout = 'page_first_direct'

    def server(self, seed: int) -> tuple:
        """A cache as a server has it at its start."""
        server = fixtures.build_fixture(self.cfg)
        self.beside(server[2])
        self._init_hicache(server[0])
        for host in _hosts(server).values():
            fill(host, seed)
        return server

    def beside(self, requests: object) -> None:
        """What the model keeps beside its pools."""

    def _init_hicache(self, cache: object, **_: object) -> None:
        extra = {
            'backend_name': 'kv-cache-lru', 'module_path': 'kv_cache_lru.hicache', 'class_name': 'KvCacheLru', 'interface_v1': 1,
            'hicache_storage_pass_prefix_keys': True, 'prefetch_threshold': 1, 'tokens_per_second': 50, 'socket': self.daemon.socket,
        }
        args = ServerArgs(
            model_path='dummy', page_size=PAGE, hicache_io_backend='direct', hicache_mem_layout=self.layout,
            hicache_write_policy='write_through', hicache_storage_backend='dynamic',
            hicache_storage_backend_extra_config=json.dumps(extra), hicache_storage_prefetch_policy='wait_complete',
        )
        args._mamba_cache_chunk_size = PAGE
        set_global_server_args_for_scheduler(args)
        self.enterContext(get_parallel().override(tp_rank=0, tp_size=1, pp_rank=0, pp_size=1))
        cache.init_hicache(args, cache.cache_init_params)
        controller = cache.cache_controller
        self.addCleanup(fixtures.drop_hicache_atexit_pin, cache)
        self.addCleanup(cache.release_host_resources)
        self.addCleanup(controller._stop_storage_threads)
        cache.write_through_threshold, cache.load_back_threshold = 1 << 30, 0
        controller.prefetch_capacity_limit = controller.mem_pool_host.size

    def write(self, server: tuple, tokens: list[int]) -> None:
        self._insert(*server, tokens)
        leaf = fixtures.match_prefix(server[0], tokens).last_device_node
        self._backup_node(server[0], leaf)
        self._write_path_to_l3(server[0], leaf)
        self._flush_l3_backups(server[0])

    def read(self, server: tuple, tokens: list[int]) -> int:
        """Tokens that come back to the memory of the host."""
        cache, request = server[0], CacheRequestHandle('read', 0)
        cache.prefetch_from_storage(request, cache.root_node_handle(), array('q', tokens), None, None)
        self._run_prefetch_to_completion(cache, request)
        return fixtures.match_prefix(cache, tokens).host_hit_length

    def pages(self, server: tuple, tokens: list[int]) -> dict[str, list[torch.Tensor]]:
        """The bytes of every page that this context has in the memory of the host."""
        cache, hosts, pages = server[0], _hosts(server), defaultdict(list)
        for node in self._path_chain(cache, fixtures.match_prefix(cache, tokens).last_host_node):
            for component in self.cfg.components:
                places = fixtures.node_host_value(cache, node, component)
                if places is not None:
                    host = hosts[POOLS[component]]
                    pages[POOLS[component]] += content(host, (places[::host.page_size] // host.page_size).tolist())
        return pages

    def test_another_server_reads_what_the_first_one_wrote(self):
        first, second = self._make_seq(1, 6), self._make_seq(1, 14)
        writer = self.server(1)
        self.write(writer, first)
        self.write(writer, second)
        expected = self.pages(writer, second)
        self.assertEqual(sorted(expected), sorted(POOLS[component] for component in self.cfg.components))
        self.daemon.restart()
        reader = self.server(2)
        self.assertEqual(self.read(reader, second), len(second))
        found = self.pages(reader, second)
        self.assertEqual(sorted(found), sorted(expected))
        self.assertEqual(len(found['kv']), 14)
        for name, pages in found.items():
            # of the other pools, the last pages are enough to go on
            self.assertTrue(same(pages, expected[name][-len(pages):]), name)
        reader[0].sanity_check()

    def test_a_context_that_is_not_there_is_read_again(self):
        reader = self.server(1)
        self.assertEqual(self.read(reader, self._make_seq(1, 8)), 0)


def _hosts(server: tuple) -> dict[str, HostKVCache]:
    return {str(entry.name): entry.host_pool for entry in server[0].cache_controller.mem_pool_host.entries}


class Attention(Trees, DaemonTestCase):
    cfg = CacheConfig(components=(ComponentType.FULL,), **SIZES)


class SlidingWindow(Trees, DaemonTestCase):
    cfg = CacheConfig(components=(ComponentType.FULL, ComponentType.SWA), sliding_window_size=2 * PAGE, **SIZES)


class LinearAttention(Trees, DaemonTestCase):
    cfg = CacheConfig(
        components=(ComponentType.FULL, ComponentType.MAMBA), enable_mamba_extra_buffer=True, mamba_cache_size=60, **SIZES
    )


class Qwen4(LinearAttention):
    """With the tokens that Qwen4 keeps beside the states of its linear attention."""

    def beside(self, requests: object) -> None:
        requests.mamba_pool.register_slot_state(NGramPool(
            size=self.cfg.mamba_cache_size, spec_state_size=self.cfg.max_num_reqs, context_len=3, eos_token_id=0, device='cpu',
            enable_memory_saver=False, speculative_num_draft_tokens=3,
        ))


if __name__ == '__main__':
    main()
