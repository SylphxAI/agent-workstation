"""Same storyboard through the shipping Axum bridge and shipping Chromium viewer."""
import argparse
import asyncio
import json
import os
import time
import subprocess
from pathlib import Path

from common import BIN, cdp_connection, child, chromium, fixture, load, sway, timing, write_json
from stream import capture, cpu_pct, cpu_ticks, live_rfb, storyboard

# Observe at the browser's real WebSocket and immediately after canvas commit.
# The receiver ACK publishes that commit; production source is not modified.
OBSERVE = r'''(() => {
  const rows = window.waystreamRows = [];
  const send = WebSocket.prototype.send;
  WebSocket.prototype.send = function(data) {
    if (this.protocol === 'waystream.v1' && data instanceof ArrayBuffer) {
      const seq = new DataView(data).getUint32(0, true);
      if (rows[seq]) rows[seq].commit_ms = performance.now() - rows[seq].receive;
    }
    return send.apply(this, arguments);
  };
  window.WebSocket = class extends WebSocket {
    constructor(url, protocol) {
      super(url, protocol);
      if (protocol !== 'waystream.v1') return;
      this.addEventListener('message', ({data}) => {
        const seq = new DataView(data).getUint32(0, true);
        rows[seq] = { receive: performance.now(), bytes: data.byteLength };
      });
    }
  };
})()'''


async def ready(cdp, page):
    await cdp.evaluate(page, '''new Promise(resolve => {
      const signal = document.querySelector('#signal');
      const check = () => { if (signal.dataset.state === 'view') { observer.disconnect(); resolve(); } };
      const observer = new MutationObserver(check);
      observer.observe(signal, {attributes:true}); check();
    })''')


async def candidate(out, cpus, chrome, no_sandbox):
    out.mkdir(parents=True, exist_ok=True)
    async with sway(out, cpus) as env, chromium(out, cpus, chrome, env=env, no_sandbox=no_sandbox) as ep:
        async with cdp_connection(ep) as cdp:
            with fixture() as url:
                page = await cdp.page()
                await load(cdp, page, url)
                assert await cdp.evaluate(page, '[innerWidth,innerHeight,devicePixelRatio]') == [1920,1080,1]
                socket = Path(env['XDG_RUNTIME_DIR']) / env['WAYLAND_DISPLAY']
                async with child([BIN / 'waystream_host', socket], out / 'host.log', env=env,
                        stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE) as host:
                    viewer_url = (await asyncio.wait_for(host.stdout.readline(), 10)).decode().strip()
                    # The pinned two CPUs cover source Chromium, compositor and native sender;
                    # the separate viewer may use other CPUs like a real remote receiver.
                    viewer_cpus = sorted(os.sched_getaffinity(0) - set(map(int, cpus.split(','))))
                    assert viewer_cpus, 'provide a separate CPU for the receiving Chromium'
                    async with chromium(out, ','.join(map(str, viewer_cpus)), chrome, no_sandbox=no_sandbox) as viewer_ep:
                        async with cdp_connection(viewer_ep) as d:
                            dp = await d.page()
                            await d.call('Page.addScriptToEvaluateOnNewDocument', {'source': OBSERVE}, dp)
                            await load(d, dp, viewer_url)
                            await ready(d, dp)
                            assert await d.evaluate(dp, 'document.querySelector("canvas").width') == 1920
                            def cpu_clock():
                                return cpu_ticks(host.pid)
                            ticks = {}
                            def observe(key, edge):
                                ticks.setdefault(key, []).append(cpu_clock())
                            # Convert browser performance timestamps to host MONOTONIC with bounded bracket.
                            before = time.monotonic_ns()
                            browser_ms = await d.evaluate(dp, 'performance.now()')
                            after = time.monotonic_ns()
                            offset = (before + after) // 2 - int(browser_ms * 1e6)
                            windows = await storyboard(cdp, page, observe)
                            records = await d.evaluate(dp, 'window.waystreamRows')
                    host.stdin.write(b'quit\n')
                    await host.stdin.drain()
                    assert await asyncio.wait_for(host.wait(), 10) == 0
    rows = {}
    for key, (a, b, raf) in windows.items():
        samples = [r for r in records if r and a <= offset + int(r['receive'] * 1e6) < b]
        dt = (b-a)/1e9
        elapsed = [r['commit_ms'] for r in samples if 'commit_ms' in r]
        # Server-to-browser frame overhead is 2/4/10 bytes in addition to the payload.
        wire = lambda n: n + (2 if n < 126 else 4 if n < 65536 else 10)
        rows[key] = {'seconds': dt, 'updates': len(samples), 'raf': raf,
                     'kbps': sum(wire(r['bytes']) for r in samples)*.008/dt,
                     'receive_to_commit_ms': timing(elapsed) if elapsed else None,
                     'server_cpu_pct_of_2': cpu_pct((ticks[key][1]-ticks[key][0])*1e9/os.sysconf('SC_CLK_TCK'), dt)}
    write_json(out / 'live.json', {'regimes': rows, 'samples': records, 'alignment_uncertainty_ms': (after-before)/2e6})


async def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--cpus', required=True)
    p.add_argument('--chrome', default='chromium')
    p.add_argument('--no-chrome-sandbox', action='store_true')
    p.add_argument('--out', required=True, type=Path)
    p.add_argument('--trace', action='store_true', help='also retain a raw capture for exact offline comparison')
    a = p.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    write_json(a.out/'environment.json', {
        'commit': subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip(),
        'cpu': subprocess.check_output(['lscpu'], text=True), 'affinity': a.cpus,
        'cpu_max': Path('/sys/fs/cgroup/cpu.max').read_text().strip(),
        'chrome': subprocess.check_output([a.chrome, '--version'], text=True).strip(),
        'sway': subprocess.check_output(['sway', '--version'], text=True).strip(),
    })
    await candidate(a.out/'waystream', a.cpus, a.chrome, a.no_chrome_sandbox)
    await live_rfb(a.out/'rfb', a.cpus, a.chrome, a.no_chrome_sandbox)
    if a.trace:
        # Do not let the CDP/recording Python process escape the pinned capture budget.
        os.sched_setaffinity(0, set(map(int, a.cpus.split(','))))
        await capture(a.out/'trace', a.cpus, a.chrome, a.no_chrome_sandbox)
    for key, filename in [('waystream','live.json'),('rfb','rfb.json')]:
        print(key, json.dumps(json.loads((a.out/key/filename).read_text())['regimes']))


if __name__ == '__main__':
    asyncio.run(main())
