"""CPU streaming trial: real compositor trace, codec A/B, and live RFB calibration."""
import asyncio
import io
import json
import math
import os
import resource
import struct
import zlib
from collections import Counter
from fractions import Fraction
from pathlib import Path
from time import monotonic_ns, perf_counter_ns, process_time_ns

import av
import numpy as np
from PIL import Image, features

from common import BIN, cdp_connection, child, chromium, fixture, load, sway, timing, version, wait_path, write_json

W, H, FPS = 1920, 1080, 60
GEOMETRY = (H, W, 4)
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


class Video:
    def __init__(self, encoder, pix):
        self.encoder = av.CodecContext.create(encoder,'w')
        e = self.encoder
        e.width, e.height, e.pix_fmt = W, H, pix
        e.thread_count, e.gop_size, e.max_b_frames = 2, FPS*2, 0
        e.time_base, e.framerate = Fraction(1,FPS), Fraction(FPS,1)
        if encoder == 'libx264':
            e.options = {'preset':'ultrafast','tune':'zerolatency','crf':'23','sc_threshold':'0'}
            dec = 'h264'
        else:
            e.options = {'usage':'realtime','cpu-used':'8','crf':'32','lag-in-frames':'0','row-mt':'1',
                         'aom-params':'tune-content=screen'}
            dec = 'libdav1d'
        e.open()
        if e.options:
            raise RuntimeError(f'unapplied codec options {e.options}')
        self.decoder = av.CodecContext.create(dec,'r')
        self.decoder.thread_count = 2 if dec == 'libdav1d' else 1
        if dec == 'libdav1d':
            self.decoder.options = {'max_frame_delay':'1'}
        self.decoder.open()
        self.pts = 0

    def encode(self, bgrx):
        frame = av.VideoFrame.from_ndarray(bgrx,format='bgra').reformat(format=self.encoder.pix_fmt)
        frame.pts = self.pts
        self.pts += 1
        packets = self.encoder.encode(frame)
        if not packets:
            raise RuntimeError('video encoder buffered an immediate-output sample')
        return packets

    def decode(self, packets):
        frames = [f for p in packets for f in self.decoder.decode(p)]
        if len(frames) != 1:
            raise RuntimeError(f'video decoder produced {len(frames)} frames')
        return frames[0].to_ndarray(format='rgb24')


class Stills:
    def __init__(self, name):
        self.name = name
        self.codecs = {}

    def encode(self, rgb):
        if self.name == 'qoi':
            h,w,_ = rgb.shape
            if (w,h) not in self.codecs:
                c = av.CodecContext.create('qoi','w')
                c.width,c.height,c.pix_fmt,c.thread_count,c.time_base = w,h,'rgb24',1,Fraction(1,FPS)
                c.open()
                self.codecs[w,h] = c
            [packet] = self.codecs[w,h].encode(av.VideoFrame.from_ndarray(rgb,format='rgb24'))
            return bytes(packet)
        dest = io.BytesIO()
        if self.name == 'webp':
            Image.fromarray(rgb).save(dest,'WEBP',lossless=True,method=0,quality=10,exact=True)
        else:
            Image.fromarray(rgb).save(dest,'PNG',compress_level=1)
        return dest.getvalue()

    def decode(self, data):
        return np.asarray(Image.open(io.BytesIO(data)).convert('RGB'))


def approx_area(boxes):
    # Wayland sends disjoint regions in this compositor. Clamp defensively.
    return min(1.,sum(w*h for _,_,w,h in boxes)/(W*H))


class Hybrid:
    GAP_NS = 75_000_000

    def __init__(self, fmt):
        self.still = Stills(fmt)
        self.video = None
        self.prev_large_ns = None
        self.fb = np.zeros((H,W,3), np.uint8)
        self.displayed = self.fb

    def encode(self, frame, meta):
        ts, boxes = meta['present_ns'], meta['refined']
        # One-shot settle is scheduled after the last actual high-motion event.
        if meta.get('repair'):
            self.video, self.prev_large_ns = None, None
            boxes = [(0,0,W,H)]
        elif not boxes:
            return 'skip',[]
        else:
            area = approx_area(boxes)
            large = area >= .35
            continuous = large and self.prev_large_ns is not None and ts-self.prev_large_ns <= self.GAP_NS
            self.prev_large_ns = ts if large else None
            if continuous:
                if self.video is None:
                    self.video = Video('libx264','yuv420p')
                return 'video',self.video.encode(frame)
            if self.video is not None:
                boxes = [(0,0,W,H)]
                self.video = None
        parts = []
        for x,y,w,h in boxes:
            rgb = np.ascontiguousarray(frame[y:y+h,x:x+w,2::-1])
            parts.append((x,y,w,h,self.still.encode(rgb)))
        return 'rects',parts

    def decode(self, mode, parts):
        if mode == 'video':
            self.displayed = self.video.decode(parts)
            return self.displayed, sum(p.size+4 for p in parts)+1
        if mode == 'skip':
            return self.displayed, 0
        for x,y,w,h,data in parts:
            self.fb[y:y+h,x:x+w] = self.still.decode(data)
        self.displayed = self.fb
        return self.displayed, sum(len(data)+12 for *_,data in parts)+3


def events(frames, hybrid, windows):
    """Replay compositor events plus the same one-shot idle repair a live loop would arm."""
    deadline, latest = None, None
    for f in frames:
        ts = f['present_ns']
        if hybrid is not None and deadline is not None and deadline < ts:
            phase = next((k for k,(a,b,_) in windows.items() if a <= deadline < b), 'setup')
            yield dict(latest, present_ns=deadline, regime=phase, repair=True)
            deadline = None
        yield f
        if hybrid is not None:
            if hybrid.video is None:
                deadline = None
            elif f['refined']:
                deadline, latest = ts + Hybrid.GAP_NS, f
    if deadline is not None:
        phase = next((k for k,(a,b,_) in windows.items() if a <= deadline < b), 'setup')
        yield dict(latest, present_ns=deadline, regime=phase, repair=True)


def fidelity(src, dst):
    # Full-frame RGB MSE, and conventional 11x11 Gaussian-window luma SSIM.
    from scipy.ndimage import gaussian_filter
    changed = int(np.count_nonzero(np.any(src != dst,axis=2)))
    if not changed:
        return {'changed_pixels':0,'psnr_db':'inf','ssim_y':1.0}
    diff = src.astype(np.float32) - dst
    mse = float(np.mean(diff*diff))
    y1,y2 = (sum(image[:,:,i].astype(np.float32)*k for i,k in enumerate((.299,.587,.114))) for image in (src,dst))
    smooth = lambda y: gaussian_filter(y, 1.5, radius=5)[5:-5,5:-5]
    mu1,mu2 = smooth(y1),smooth(y2)
    v1,v2,cov = smooth(y1*y1)-mu1**2,smooth(y2*y2)-mu2**2,smooth(y1*y2)-mu1*mu2
    c1,c2 = (255*.01)**2,(255*.03)**2
    ssim = ((2*mu1*mu2+c1)*(2*cov+c2))/((mu1**2+mu2**2+c1)*(v1+v2+c2))
    return {'changed_pixels':changed,'psnr_db':10*math.log10(255**2/mse),'ssim_y':float(np.mean(ssim))}


def samples(codec, raw, frames, windows, capture_cpu):
    hybrid = codec.startswith('hybrid_')
    video = codec.startswith(('h264_','av1_'))
    obj = (Hybrid(codec.split('_')[1]) if hybrid else
           Video('libaom-av1' if codec.startswith('av1') else 'libx264',
                 'yuv444p' if codec.endswith('444') else 'yuv420p') if video else Stills('png'))
    result = []
    for meta in events(frames, obj if hybrid else None, windows):
        data = raw[meta['idx']]
        c0, t0 = process_time_ns(), perf_counter_ns()
        if hybrid:
            mode, parts = obj.encode(data,meta)
        elif video:
            mode, parts = 'video',obj.encode(data)
        else:
            mode, parts = 'png',obj.encode(np.ascontiguousarray(data[:,:,2::-1]))
        t1, c1 = perf_counter_ns(), process_time_ns()
        if hybrid:
            decoded, size = obj.decode(mode,parts)
        elif video:
            decoded,size = obj.decode(parts),sum(p.size for p in parts)
        else:
            decoded,size = obj.decode(parts),len(parts)
        t2, c2 = perf_counter_ns(), process_time_ns()
        # Score the quiet/settled state from the agreed 180 ms transition mark.
        # Also validate the immediate bit-exact repair frame when the timer fires.
        is_settle = (meta['regime'] == 'settle' and
                     (meta.get('repair') or meta['present_ns'] >= windows['settle'][0]+180_000_000))
        checked = fidelity(data[:,:,2::-1], decoded) if is_settle else None
        if hybrid and mode == 'rects' and not np.array_equal(data[:,:,2::-1],decoded):
            raise AssertionError(f'lossless reconstruction differs at frame {meta["idx"]}')
        result.append({'frame':meta['idx'],'present_ns':meta['present_ns'],'regime':meta['regime'],'enc_ms':(t1-t0)/1e6,
                       'dec_ms':(t2-t1)/1e6,'serial_ms':(t2-t0)/1e6,'enc_cpu_ns':c1-c0,
                       'dec_cpu_ns':c2-c1,'bytes':size,'mode':mode,'repair':meta.get('repair',False),'settled':checked})
    rows = {}
    for k,(a,b,n) in windows.items():
        dt = (b-a)/1e9
        items = [r for r in result if r['regime'] == k]
        enc,dec = (sum(r[field] for r in items) for field in ('enc_cpu_ns','dec_cpu_ns'))
        capt = capture_cpu[k]['net_estimated_ns']
        packets = [r for r in items if r['bytes']]
        rows[k] = {'seconds':dt,'raf':n,'frames':len(items), 'kbps':sum(r['bytes'] for r in items)*.008/dt,
                  'mode_counts':dict(Counter(r['mode'] for r in items)), 'transmitted':len(packets),
                  'server_cpu_pct_of_2':cpu_pct(enc+capt,dt),'codec_cpu_pct_of_2':cpu_pct(enc+dec,dt),
                  'encode_cpu_pct_of_2':cpu_pct(enc,dt),'decode_cpu_pct_of_2':cpu_pct(dec,dt),
                  'capture_cpu_pct_of_2':cpu_pct(capt,dt),
                  'capture_including_trace_io_cpu_pct_of_2':cpu_pct(capture_cpu[k]['gross_ns'],dt),
                  **{field:timing([r[field] for r in packets]) if packets else None for field in ('enc_ms','dec_ms','serial_ms')}}
    quality = [r['settled'] for r in result if r['settled'] is not None]
    return {'regimes':rows, 'samples':result, 'settle':quality}


def score(out, trace):
    m = json.loads((trace/'trace.json').read_text())
    raw = np.memmap(trace/'frames.bgrx',dtype=np.uint8,mode='r',shape=(len(m['frames']),*GEOMETRY))
    data = {}
    for codec in ('png_full','h264_420','h264_444','av1_420','hybrid_qoi','hybrid_webp'):
        # Pre-touch a byte per 4 KiB page before timing (trace remains memory-mapped).
        _ = raw.ravel()[::4096].sum()
        print(f'Encoding {len(raw)} frames: {codec}',flush=True)
        data[codec] = samples(codec,raw,m['frames'],m['windows'],m['capture_cpu'])
    gates = {}
    for codec in ('hybrid_qoi','hybrid_webp'):
        r = data[codec]['regimes']
        idle,scroll = (r[key]['server_cpu_pct_of_2'] for key in ('idle','scroll'))
        gates[codec] = {'idle_pass':idle<=3,'scroll_pass':scroll<=35,
            'cpu_kill':any(r[k]['server_cpu_pct_of_2']>60 for k in ('idle','typing','scroll')),
            'settle_pass':bool(data[codec]['settle']) and all(x['changed_pixels']==0 for x in data[codec]['settle']),
            'scroll_video_exercised':r['scroll']['mode_counts'].get('video',0)>0,
            'video_only_during_scroll':not any(s['mode']=='video' and
                 (s['regime'] in ('idle','typing') or s['settled'] is not None) for s in data[codec]['samples'])}
    write_json(out/'stream.json', {'codecs':data,'gates':gates,'trace_counts':m['counts'],
        'av_library_versions':av.library_versions,'libwebp':features.version('webp'),
        'max_rss_kib':resource.getrusage(resource.RUSAGE_SELF).ru_maxrss})
