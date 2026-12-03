"""1080p Chromium storyboard, Wayland trace, and WayVNC baseline."""
import asyncio
import json
import os
import struct
import zlib
from collections import Counter
from pathlib import Path
from time import monotonic_ns, perf_counter_ns, process_time_ns

import numpy as np

from common import BIN, cdp_connection, child, chromium, fixture, load, sway, timing, wait_path, write_json

W, H = 1920, 1080
REGIMES = dict(idle=2.1, typing=2.25, scroll=2.6, settle=.65)


def cpu_ticks(pid):
    fields = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()
    return int(fields[11]) + int(fields[12])


def cpu_pct(ns, seconds):
    return 100 * ns / (2e9 * seconds)


async def storyboard(cdp, page, observe=None):
    windows = {}
    for key, seconds in REGIMES.items():
        start = monotonic_ns()
        if observe:
            observe(key, 'start')
        n = await cdp.evaluate(page, f'runRegime({key!r},{seconds})')
        if observe:
            observe(key, 'stop')
        end = monotonic_ns()
        windows[key] = (start, end, n)
    return windows


async def capture(out, cpus, chrome, no_sandbox):
    out.mkdir(parents=True, exist_ok=True)
    async with sway(out, cpus) as env, chromium(out, cpus, chrome, env=env, no_sandbox=no_sandbox) as ep:
        async with cdp_connection(ep) as cdp:
            with fixture() as url:
                page = await cdp.page()
                await load(cdp, page, url)
                actual = await cdp.evaluate(page, '[innerWidth,innerHeight,devicePixelRatio]')
                if actual != [W, H, 1]:
                    raise RuntimeError(f'unexpected Chromium viewport: {actual}')
                async with child([BIN / 'damage_capture', out.resolve()], out / 'capture.log', env=env,
                        stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE) as cap:
                    async def read_tap():
                        return json.loads(await cap.stdout.readline())
                    first = await asyncio.wait_for(read_tap(), 10)
                    taps = [first]
                    async def read_all():
                        async for line in cap.stdout:
                            taps.append(json.loads(line))
                    reader = asyncio.create_task(read_all())
                    capture_cpu = {}
                    def observe(key, edge):
                        capture_cpu.setdefault(key, []).append(cpu_ticks(cap.pid))
                    windows = await storyboard(cdp, page, observe)
                    cap.stdin.write(b'stop\n')
                    await cap.stdin.drain()
                    if await asyncio.wait_for(cap.wait(), 10):
                        raise RuntimeError('compositor trace process failed')
                    await reader
    flush = taps.pop()
    frames = [json.loads(r) for r in (out / 'damage.jsonl').read_text().splitlines()]
    for frame in frames:
        at = frame['present_ns']
        frame['regime'] = next((k for k, (start,end,_) in windows.items() if start <= at < end), 'setup')
    counts = Counter(f['regime'] for f in frames)
    if len(frames) < 121 or not all(counts[k] for k in REGIMES):
        raise AssertionError(f'not enough real damage callbacks: {counts}; {windows=}')
    per_regime = {}
    hz = os.sysconf('SC_CLK_TCK')
    for k,(a,b,_) in windows.items():
        lo = max((x['trace_cpu_ns'] for x in taps if x['present_ns'] < a),default=0)
        hi = max((x['trace_cpu_ns'] for x in taps if x['present_ns'] < b),default=0)
        gross = (capture_cpu[k][1]-capture_cpu[k][0])*1e9/hz
        per_regime[k] = {'gross_ns':gross, 'trace_io_ns':hi-lo,
                         'net_estimated_ns':max(0,gross-(hi-lo))}
    write_json(out / 'trace.json', {'windows': windows, 'counts': counts, 'frames': frames,
                                    'capture_cpu': per_regime, 'capture_process_totals':flush})
    print(f'Wayland trace damage callbacks: {dict(counts)}; rAF counts: {[w[2] for w in windows.values()]}', flush=True)


class RFB:
    """Minimal view-only RFB 3.8 client. Requests Tight (lossless), allows raw fallback."""
    def __init__(self, reader, writer):
        self.reader, self.writer = reader, writer
        self.count = 0
        self.inflaters = [zlib.decompressobj() for _ in range(4)]
        self.framebuffer = np.zeros((H, W, 3), dtype=np.uint8)
        self.updates = []

    async def read(self, n):
        data = await self.reader.readexactly(n)
        self.count += n
        return data

    async def send(self, data):
        self.writer.write(data)
        await self.writer.drain()

    async def request(self, incremental):
        await self.send(struct.pack('!BBHHHH', 3, incremental, 0, 0, W, H))

    async def setup(self):
        hello = await self.read(12)
        if hello != b'RFB 003.008\n':
            raise RuntimeError(f'expected RFB 3.8, got {hello!r}')
        await self.send(hello)
        types = await self.read((await self.read(1))[0])
        if 1 not in types:
            raise RuntimeError('expected RFB None security on a private UNIX socket')
        await self.send(b'\x01')
        if await self.read(4) != b'\0' * 4:
            raise RuntimeError('RFB security handshake failed')
        await self.send(b'\x01')
        w, h, ln = struct.unpack('!HH16xI', await self.read(24))
        if (w, h) != (W,H):
            raise RuntimeError(f'unexpected RFB framebuffer {w}x{h}')
        await self.read(ln)
        # RGBX for raw; Tight's 3-byte pixel packs R,G,B regardless of shifts.
        fmt = struct.pack('!BBBBHHHBBB3x', 32,24,0,1,255,255,255,0,8,16)
        await self.send(b'\0'*4 + fmt + struct.pack('!BBHiii',2,0,3,7,0,-224))
        await self.request(False)
        await asyncio.wait_for(self.update(), 10)
        self.updates.clear()
        await self.request(True)

    async def length(self):
        n = 0
        for i in range(3):
            b = (await self.read(1))[0]
            n |= (b if i == 2 else b & 127) << (7*i)
            if i == 2 or b < 128:
                return n

    async def update(self):
        before = self.count
        if await self.read(1) != b'\0':
            raise RuntimeError('unexpected non-framebuffer RFB server message')
        first = monotonic_ns()
        _, rectangles = struct.unpack('!BH',await self.read(3))
        time_ns, types = 0, Counter()
        for _ in range(rectangles):
            x,y,w,h,kind = struct.unpack('!HHHHi',await self.read(12))
            if kind == -224:
                break
            if x+w > W or y+h > H or not w or not h:
                raise RuntimeError(f'invalid RFB rectangle {(x,y,w,h,kind)}')
            if kind == 7:
                control = (await self.read(1))[0]
                sub = control >> 4
                if sub == 8:
                    payload = await self.read(3)
                elif sub == 9:
                    payload = await self.read(await self.length())
                elif sub <= 3:
                    payload = await self.read(w*h*3 if w*h*3 < 12 else await self.length())
                else:
                    raise RuntimeError(f'unexpected Tight filter/control {sub}')
            elif kind == 0:
                sub, payload = 10, await self.read(w*h*4)
                control = 0
            else:
                raise RuntimeError(f'unexpected RFB encoding {kind}')
            started = perf_counter_ns()
            target = self.framebuffer[y:y+h, x:x+w]
            for i in range(4):
                if control & (1 << i):
                    self.inflaters[i] = zlib.decompressobj()
            if sub <= 3:
                raw = payload if w*h*3 < 12 else self.inflaters[sub].decompress(payload)
                target[:] = np.frombuffer(raw, np.uint8).reshape(h,w,3)
                types['Tight/zlib'] += 1
            elif sub == 8:
                target[:] = tuple(payload)
                types['Tight/fill'] += 1
            elif sub == 9:
                target[:] = np.asarray(Image.open(io.BytesIO(payload)).convert('RGB'))
                types['Tight/JPEG'] += 1
            else:
                target[:] = np.frombuffer(payload,np.uint8).reshape(h,w,4)[:,:,:3]
                types['Raw'] += 1
            time_ns += perf_counter_ns() - started
        self.updates.append({'first_ns':first, 'bytes':self.count-before, 'dec_ms':time_ns/1e6,
                            'receive_decode_ms':(monotonic_ns()-first)/1e6, 'encodings':dict(types)})

    async def receive(self):
        while True:
            await self.update()
            await self.request(True)


async def live_rfb(out, cpus, chrome, no_sandbox):
    out.mkdir(parents=True, exist_ok=True)
    async with sway(out, cpus) as env, chromium(out, cpus, chrome,env=env,no_sandbox=no_sandbox) as ep:
        async with cdp_connection(ep) as cdp:
            with fixture() as url:
                page = await cdp.page()
                await load(cdp,page,url)
                socket = Path(env['XDG_RUNTIME_DIR']) / 'bench-vnc.sock'
                # Match the shipping 30 fps cap. Run noVNC-independent RFB on the private socket.
                async with child(['taskset','-c',cpus,'wayvnc','--unix-socket','--disable-input',socket],
                                 out/'wayvnc.log',env=env) as server:
                    await wait_path(socket,server)
                    reader,writer = await asyncio.open_unix_connection(socket)
                    try:
                        rfb = RFB(reader,writer)
                        await rfb.setup()
                        task = asyncio.create_task(rfb.receive())
                        ticks, client = {}, {}
                        def observe(key, edge):
                            ticks.setdefault(key,[]).append(cpu_ticks(server.pid))
                            client.setdefault(key,[]).append(process_time_ns())
                        try:
                            windows = await storyboard(cdp,page,observe)
                        finally:
                            task.cancel()
                            await asyncio.gather(task,return_exceptions=True)
                        if not task.cancelled() and task.exception() is not None:
                            raise task.exception()
                        rows = {}
                        for k,(a,b,raf) in windows.items():
                            updates = [u for u in rfb.updates if a <= u['first_ns'] < b]
                            dt = (b-a)/1e9
                            names = Counter()
                            for u in updates:
                                names.update(u['encodings'])
                            rows[k] = {'seconds':dt, 'raf':raf,'updates':len(updates),
                                'dec_ms':timing([u['dec_ms'] for u in updates]) if updates else None,
                                'receive_decode_ms':timing([u['receive_decode_ms'] for u in updates]) if updates else None,
                                'kbps':sum(u['bytes'] for u in updates)*.008/dt,
                                'server_cpu_pct_of_2':cpu_pct((ticks[k][1]-ticks[k][0])*1e9/os.sysconf('SC_CLK_TCK'),dt),
                                'driver_and_decoder_cpu_pct_of_2':cpu_pct(client[k][1]-client[k][0],dt),
                                'encodings':dict(names)}
                        if not all(rows[k]['updates'] for k in REGIMES):
                            raise RuntimeError(f'WayVNC trace missing a regime: {rows}')
                        write_json(out/'rfb.json',{'regimes':rows, 'updates':rfb.updates, 'wayvnc':version('wayvnc')})
                    finally:
                        writer.close()
                        await writer.wait_closed()
