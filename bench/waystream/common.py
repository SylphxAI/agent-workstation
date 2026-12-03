"""Loopback fixture and raw flattened CDP transport shared by the two trials."""
import asyncio
import contextlib
import functools
import http.server
import json
import orjson
import os
import signal
import statistics
import subprocess
import tempfile
import threading
from pathlib import Path
from urllib.parse import urlencode

from websockets.asyncio.client import connect

HERE = Path(__file__).resolve().parent
BIN = HERE / 'native/target/release'


def compact(obj):
    return json.dumps(obj, separators=(',', ':'), ensure_ascii=False)


def timing(samples):
    return {'p50': statistics.median(samples),
            'p95': sorted(samples)[max(0, (len(samples) * 95 + 99) // 100 - 1)]}


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


@contextlib.contextmanager
def fixture():
    # Distinct schemeful sites, not just distinct ports (which wouldn't force OOPIFs).
    servers = list(http.server.ThreadingHTTPServer(('127.0.0.1', 0),
        functools.partial(Quiet, directory=HERE / 'fixtures')) for _ in range(3))
    workers = [threading.Thread(target=s.serve_forever, daemon=True) for s in servers]
    for t in workers:
        t.start()
    root, outer, inner = (f'http://{host}:{s.server_port}' for host, s in
                         zip(('localhost', '127.0.0.1', 'inner.hq599.test'), servers))
    try:
        yield root + '/console.html?' + urlencode({'outer': outer + '/frame.html?' +
                    urlencode({'next': inner + '/frame.html'})})
    finally:
        for s in servers:
            s.shutdown()
            s.server_close()
        for t in workers:
            t.join()


@contextlib.asynccontextmanager
async def child(argv, log, **kwargs):
    with open(log, 'wb') as err:
        proc = await asyncio.create_subprocess_exec(*map(str, argv), stderr=err,
                         start_new_session=True, **kwargs)
        try:
            yield proc
        finally:
            if proc.returncode is None:
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGTERM)
                try:
                    await asyncio.wait_for(proc.wait(), 4)
                except TimeoutError:
                    with contextlib.suppress(ProcessLookupError):
                        os.killpg(proc.pid, signal.SIGKILL)
                    await proc.wait()


async def wait_path(path, proc):
    # Startup readiness only; capture/pacing never uses this.
    for _ in range(200):
        if path.exists():
            return
        if proc.returncode is not None:
            raise RuntimeError(f'child exited {proc.returncode} before {path.name} appeared')
        await asyncio.sleep(.05)
    raise TimeoutError(path)


@contextlib.asynccontextmanager
async def sway(out, cpus):
    with tempfile.TemporaryDirectory(prefix='p3-sway-') as tmp:
        work = Path(tmp)
        env = os.environ | dict(XDG_RUNTIME_DIR=tmp, WAYLAND_DISPLAY='wayland-1',
              SWAYSOCK=str(work / 'ipc'), WLR_BACKENDS='headless', WLR_RENDERER='pixman',
              WLR_LIBINPUT_NO_DEVICES='1', WLR_HEADLESS_OUTPUTS='1')
        env.pop('DISPLAY', None)
        config = work / 'sway.conf'
        config.write_text('output HEADLESS-1 mode 1920x1080@60Hz\n'
                          'default_border none\nfocus_follows_mouse no\nxwayland disable\n')
        async with child(['taskset', '-c', cpus, 'sway', '-c', config], out / 'sway.log', env=env) as proc:
            await wait_path(work / env['WAYLAND_DISPLAY'], proc)
            yield env


@contextlib.asynccontextmanager
async def chromium(out, cpus, chrome, *, env=None, no_sandbox=False):
    with tempfile.TemporaryDirectory(prefix='p3-chrome-') as tmp:
        profile = Path(tmp)
        args = ['taskset', '-c', cpus, chrome, '--remote-debugging-port=0',
                f'--user-data-dir={profile}', '--disable-background-networking', '--no-proxy-server',
                '--site-per-process', '--host-resolver-rules=MAP inner.hq599.test 127.0.0.1',
                '--disable-gpu', '--no-first-run', '--no-default-browser-check',
                '--disable-background-timer-throttling', '--disable-renderer-backgrounding']
        args += ['--headless', '--window-size=1920,1080'] if env is None else [
                    '--ozone-platform=wayland', '--kiosk']
        if no_sandbox:
            args.append('--no-sandbox')
        async with child(args + ['about:blank'], out / 'chromium.log', env=env,
                         stdout=asyncio.subprocess.DEVNULL) as proc:
            port_file = profile / 'DevToolsActivePort'
            await wait_path(port_file, proc)
            port, path = port_file.read_text().splitlines()[:2]
            yield f'ws://127.0.0.1:{port}{path}'


class CDP:
    def __init__(self, ws):
        self.ws = ws
        self.seq = 0
        self.pending = {}
        self.listeners = []
        self.reader = asyncio.create_task(self.read())

    async def read(self):
        async for message in self.ws:
            m = orjson.loads(message)
            if 'id' in m:
                future = self.pending.get(m['id'])
                if future is not None and not future.done():
                    future.set_result(m)
            else:
                for listener in self.listeners:
                    listener(m)

    async def call(self, method, params=None, session=None):
        self.seq += 1
        i = self.seq
        q = {'id': i, 'method': method, 'params': params or {}}
        if session is not None:
            q['sessionId'] = session
        f = self.pending[i] = asyncio.get_running_loop().create_future()
        try:
            await self.ws.send(compact(q))
            r = await asyncio.wait_for(f, 20)
            if 'error' in r:
                raise RuntimeError(f'{method}: {r["error"]}')
            return r['result']
        finally:
            del self.pending[i]

    async def page(self):
        targets = (await self.call('Target.getTargets'))['targetInfos']
        page, = [t['targetId'] for t in targets if t['type'] == 'page']
        session = (await self.call('Target.attachToTarget', {'targetId': page, 'flatten': True}))['sessionId']
        return session

    async def evaluate(self, session, expression):
        r = await self.call('Runtime.evaluate', {'expression': expression, 'awaitPromise': True,
                                                'returnByValue': True}, session)
        if 'exceptionDetails' in r:
            raise RuntimeError(r['exceptionDetails'])
        return r['result'].get('value')


@contextlib.asynccontextmanager
async def cdp_connection(endpoint):
    async with connect(endpoint, max_size=32 * 1024**2, compression=None) as ws:
        cdp = CDP(ws)
        try:
            yield cdp
        finally:
            cdp.reader.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await cdp.reader


async def load(cdp, page, url):
    # DOM event, including recursively loaded fixture iframes.
    event = asyncio.Event()
    def listener(m):
        if m.get('sessionId') == page and m['method'] == 'Page.loadEventFired':
            event.set()
    cdp.listeners.append(listener)
    try:
        await cdp.call('Page.enable', session=page)
        r = await cdp.call('Page.navigate', {'url': url}, page)
        if r.get('errorText'):
            raise RuntimeError(r)
        await asyncio.wait_for(event.wait(), 10)
        await cdp.evaluate(page, 'new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))')
    finally:
        cdp.listeners.remove(listener)


def version(binary, arg='--version'):
    return subprocess.check_output([binary, arg], stderr=subprocess.STDOUT, text=True).splitlines()[0]


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True, allow_nan=False) + '\n')
