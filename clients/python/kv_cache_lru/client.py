"""The pages of an engine in kv-cache-lru, with the standard library alone. See README.md.

A call finds nothing when the daemon is absent, slow or refuses: an engine never fails because of it. Any thread can call: each
one has a connection of its own.
"""

import os
import select
import socket
import struct
import threading
import time
from collections.abc import Callable, Iterable, Sequence
from typing import NamedTuple, Optional

# bytes of the name of a page: a digest of its tokens and of all those before, that the engine chooses
DIGEST = 16
_LENGTHS = struct.Struct('<II')
_PLACE = struct.Struct('<QQQ')
_MOST_BUFFERS = os.sysconf('SC_IOV_MAX')
# seconds during which a daemon that did not answer in time is left alone
_REST = 5.0


class Place(NamedTuple):
    """Where a page is: a part of a content."""

    content: str
    at: int
    bytes: int


class Found(NamedTuple):
    # for each page that was asked for
    places: list[Optional[Place]]
    # how many of them, without a hole from the first one on, are faster to load than to read again
    worth: int
    # expected seconds until those are in RAM
    wait: float


class _Answer(NamedTuple):
    fields: dict[str, str]
    body: bytes
    file: Optional[int]


class Client:
    def __init__(self, path: str):
        self._path = path
        self._own = threading.local()
        self._rests_until = 0.0

    def find_pages(
        self,
        space: str,
        pages: bytes,
        before: bytes = b'',
        *,
        page_tokens: int = 0,
        tokens_per_second: float = 0.0,
        keep: Optional[float] = None,
        use: bool = False,
        bring: bool = False,
    ) -> Found:
        """Looks for pages of one context, in its order; `pages` and `before` (those the engine has already) are their digests,
        joined. With a speed of 0, all of them are worth it. `use`: what is worth it counts as used, and is guaranteed for
        `keep` more seconds. `bring`: it starts to come to RAM."""
        fields = {
            'op': 'find_pages', 'space': space, 'before': len(before) // DIGEST, 'page_tokens': page_tokens,
            'tokens_per_second': tokens_per_second, 'use': int(use), 'bring': int(bring),
        }
        answer = self._call(fields | _keep(keep), before + pages, 2.0)
        if answer is None:
            return Found([None] * (len(pages) // DIGEST), 0, 0.0)
        places = [Place(f'{content:016x}', at, size) if content else None for content, at, size in _PLACE.iter_unpack(answer.body)]
        return Found(places, int(answer.fields['pages']), float(answer.fields['wait']))

    def keep_pages(
        self,
        space: str,
        pages: Sequence[tuple[bytes, Sequence[memoryview]]],
        before: bytes = b'',
        *,
        tokens: int = 0,
        read_seconds: float = 0.0,
        owner: str = '',
        keep: Optional[float] = None,
    ) -> bool:
        """Keeps pages that follow each other as one content: the digest of each and the buffers that hold it. `tokens`: what
        their context holds at their end. `read_seconds`: what reading theirs again costs."""
        sizes = [sum(len(buffer) for buffer in buffers) for _, buffers in pages]
        count = len(before) // DIGEST
        reserve = {'op': 'reserve_pages', 'space': space, 'before': count, 'bytes': sum(sizes)}
        reserved = self._call(reserve, before, 5.0)
        if reserved is None or reserved.file is None:
            return False
        try:
            written = _move(os.pwritev, reserved.file, [buffer for _, buffers in pages for buffer in buffers], 0)
        finally:
            os.close(reserved.file)
        if not written:
            return False
        commit = {
            'op': 'commit_pages', 'ticket': reserved.fields['ticket'], 'space': space, 'owner': owner, 'before': count,
            'tokens': tokens, 'read_seconds': read_seconds,
        }
        records = b''.join(digest + size.to_bytes(8, 'little') for (digest, _), size in zip(pages, sizes))
        return self._call(commit | _keep(keep), before + records, 5.0) is not None

    def read(self, content: str, parts: Iterable[tuple[int, Sequence[memoryview]]], wait: float) -> bool:
        """Copies parts of a content: where each one starts, and the buffers it fills. Waits for the content `wait` seconds."""
        answer = self._call({'op': 'open', 'id': content, 'wait_ms': int(wait * 1e3)}, b'', wait + 2.0)
        if answer is None or answer.file is None:
            return False
        try:
            return all(_move(os.preadv, answer.file, buffers, at) for at, buffers in parts)
        finally:
            os.close(answer.file)

    def forget(self, owner: str) -> bool:
        """Deletes all that was kept for this owner."""
        return self._call({'op': 'forget', 'owner': owner}, b'', 30.0) is not None

    def _call(self, fields: dict[str, object], body: bytes, wait: float) -> Optional[_Answer]:
        """Sends a request and waits for its answer, `wait` seconds at most; `None` when it does not come or is a refusal."""
        if time.monotonic() < self._rests_until:
            return None
        try:
            link = self._link()
            link.settimeout(wait)
            header = ''.join(f'{name}={str(value).replace(chr(10), " ")}\n' for name, value in fields.items()).encode()
            link.sendall(b''.join((_LENGTHS.pack(len(header), len(body)), header, body)))
            answer = _receive(link)
        except OSError as error:
            if isinstance(error, TimeoutError):
                self._rests_until = time.monotonic() + _REST
            self._drop()
            return None
        if 'refused' not in answer.fields:
            return answer
        if answer.file is not None:
            os.close(answer.file)
        return None

    def _link(self) -> socket.socket:
        """The connection of this thread, opened when it is needed, and again when the daemon has restarted."""
        link = getattr(self._own, 'link', None)
        if link is not None:
            # between two calls the daemon sends nothing: anything to read then is the end of the connection
            watch = select.poll()
            watch.register(link, select.POLLIN)
            if not watch.poll(0):
                return link
            self._drop()
        link = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._own.link = link
        link.settimeout(2.0)
        link.connect(self._path)
        return link

    def _drop(self) -> None:
        link = getattr(self._own, 'link', None)
        self._own.link = None
        if link is not None:
            link.close()


def _keep(seconds: Optional[float]) -> dict[str, object]:
    return {} if seconds is None else {'keep': seconds}


def _receive(link: socket.socket) -> _Answer:
    # the file of a content comes with the first bytes
    start, files, _, _ = socket.recv_fds(link, _LENGTHS.size, 1, socket.MSG_CMSG_CLOEXEC)
    file = files[0] if files else None
    try:
        start += _read_exactly(link, _LENGTHS.size - len(start)) if start else b''
        if len(start) < _LENGTHS.size:
            raise ConnectionError('the daemon is gone')
        header, body = _LENGTHS.unpack(start)
        text = _read_exactly(link, header).decode()
        fields = dict(line.split('=', 1) for line in text.splitlines() if '=' in line)
        return _Answer(fields, _read_exactly(link, body), file)
    except BaseException:
        if file is not None:
            os.close(file)
        raise


def _read_exactly(link: socket.socket, size: int) -> bytes:
    data = bytearray(size)
    left = memoryview(data)
    while left:
        got = link.recv_into(left)
        if got == 0:
            raise ConnectionError('the daemon is gone')
        left = left[got:]
    return bytes(data)


def _move(move: Callable[..., int], file: int, buffers: Iterable[memoryview], at: int) -> bool:
    """Reads or writes all these buffers, from `at` on in the file."""
    left = [buffer for buffer in buffers if len(buffer)]
    first = 0
    while first < len(left):
        moved = move(file, left[first:first + _MOST_BUFFERS], at)
        if moved <= 0:
            return False
        at += moved
        while first < len(left) and moved >= len(left[first]):
            moved -= len(left[first])
            first += 1
        if moved:
            left[first] = left[first][moved:]
    return True
