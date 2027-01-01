"""Checks the Python client against a running daemon: check.py SOCKET. Run by tests/integration/daemon.rs."""

import hashlib
import os
import socket
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor

from kv_cache_lru import Client

SPACE = 'python/check'
PAGE = 300_000


def digests(pages: range) -> bytes:
    return b''.join(hashlib.sha256(str(page).encode()).digest()[:16] for page in pages)


def content(page: int) -> bytes:
    return hashlib.shake_128(str(page).encode()).digest(PAGE)


def parts(data: bytearray | bytes) -> list[memoryview]:
    """A page in two buffers of different sizes, as engines have them."""
    return [memoryview(data)[:100_000], memoryview(data)[100_000:]]


def keep(client: Client, pages: range) -> bool:
    given = [(digests(range(page, page + 1)), parts(content(page))) for page in pages]
    return client.keep_pages(SPACE, given, digests(range(pages.start)), tokens=64 * pages.stop, read_seconds=5, owner='check')


def read(client: Client, pages: range) -> list[bytes]:
    found = client.find_pages(SPACE, digests(pages), page_tokens=64, tokens_per_second=100, use=True, bring=True)
    assert found.worth == len(pages), found
    buffers = [bytearray(PAGE) for _ in pages]
    for place, buffer in zip(found.places, buffers):
        assert place.bytes == PAGE and client.read(place.content, [(place.at, parts(buffer))], 10)
    return [bytes(buffer) for buffer in buffers]


def main(path: str) -> None:
    client = Client(path)
    assert client.find_pages(SPACE, digests(range(4))).places == [None] * 4
    assert keep(client, range(0, 8)) and keep(client, range(8, 20))
    assert read(client, range(20)) == [content(page) for page in range(20)]
    found = client.find_pages(SPACE, digests(range(15, 25)), digests(range(15)), page_tokens=64, tokens_per_second=100)
    assert found.worth == 5 and found.wait == 0 and found.places[5:] == [None] * 5, found
    assert not client.keep_pages(SPACE, [(digests(range(1)), [memoryview(b'')])]), 'nothing to keep'
    assert not client.read('00000000000000ff', [(0, [memoryview(bytearray(1))])], 0)
    with ThreadPoolExecutor(4) as threads:
        for got in threads.map(lambda page: read(client, range(page, page + 2)), range(16)):
            assert len(got) == 2

    # the daemon restarts here: the next call finds it again at once
    print('kept', flush=True)
    assert sys.stdin.readline() == '\n'
    assert read(client, range(20)) == [content(page) for page in range(20)]
    open_files = len(os.listdir('/proc/self/fd'))
    assert read(client, range(20)) and len(os.listdir('/proc/self/fd')) == open_files
    assert client.forget('check') and client.find_pages(SPACE, digests(range(1))).places == [None]

    # a daemon that does not answer makes one call wait, not the next ones, of any thread
    silent = socket.socket(socket.AF_UNIX)
    silent.bind(path + '.silent')
    silent.listen(8)
    ignored = Client(path + '.silent')
    assert ignored.find_pages(SPACE, digests(range(1))).places == [None]
    since = time.monotonic()
    other = threading.Thread(target=keep, args=(ignored, range(1)))
    other.start()
    other.join()
    assert time.monotonic() - since < 1

    # without a daemon, nothing is found and nothing waits
    assert not keep(Client('/nonexistent/kv.sock'), range(1))
    print('ok')


if __name__ == '__main__':
    main(sys.argv[1])
