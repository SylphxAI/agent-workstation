"""Flattened CDP AX benchmark and exact-diff receiver for the local fixture."""
import asyncio
import base64
import io
import json
import os
import re
from contextlib import AsyncExitStack
from pathlib import Path

import tiktoken
from PIL import Image, ImageDraw

from common import BIN, cdp_connection, child, chromium, compact, fixture, load, timing, write_json

GROUPS = {
    'open shadow': ('Approve', 'Retry', 'Hold'),
    'outer release': ('Deploy', 'Rollback', 'Status'),
    'inner release': ('Deploy', 'Rollback', 'Status'),
}
LABELS = [f'{group} {verb}' for group, verbs in GROUPS.items() for verb in verbs]
CANVAS_TASK = 'Release chart: inspect saturation'


def apply(state, packet):
    rev, text, stack = state
    if 'b' not in packet:
        return packet['id'], packet['text'].splitlines(), []
    namespace, cur = rev.rsplit('-', 1)
    assert packet['b'] == int(cur)
    match packet.get('o'):
        case 'push':
            stack = [*stack, text]
            text = []
        case 'pop':
            *stack, text = stack
    text = list(text)
    last = len(text)
    for i, count, replacement in reversed(packet.get('s', [])):
        assert 0 <= i <= i + count <= last
        text[i:i+count] = replacement.splitlines()
        last = i
    return f"{namespace}-{packet['r']}", text, stack


def ref_of(label, lines):
    label = json.dumps(label, ensure_ascii=False)
    for line in lines:
        if f' {label} ' in line and (m := re.search(r'\[(@e[0-9]+)\]$', line)):
            return m[1]
    return None


async def canvas_fallback(cdp, page, lines, out):
    if ref_of(CANVAS_TASK, lines):
        raise AssertionError('the controls painted as pixels unexpectedly appeared in AX')
    b = await cdp.evaluate(page, "document.querySelector('#chart').getBoundingClientRect().toJSON()")
    x, y = b['x'], b['y']
    capture = await cdp.call('Page.captureScreenshot', {'format':'png', 'clip': {
        'x': x, 'y': y, 'width': b['width'], 'height': b['height'], 'scale':1}}, page)
    png = base64.b64decode(capture['data'])
    # Fixture-known mark geometry, NOT a vision model/recognition score.
    mark = (x + 70, y + 75)
    shot = Image.open(io.BytesIO(png)).convert('RGB')
    marked = shot.copy()
    draw = ImageDraw.Draw(marked)
    draw.rectangle((8,67,116,86), outline='#ffce61', width=2)
    draw.text((120,70),'1',fill='#ffce61')
    marked.save(out / 'canvas-scoped.png')
    for event in ('mousePressed', 'mouseReleased'):
        await cdp.call('Input.dispatchMouseEvent', {'type':event, 'x':mark[0], 'y':mark[1],
                   'button':'left', 'clickCount':1}, page)
    if await cdp.evaluate(page, "document.querySelector('#flash').textContent") != CANVAS_TASK:
        raise AssertionError('scoped fallback click did not change fixture')
    return {'reason':'requested action absent from AX', 'scope_px': list(shot.size), 'png_bytes':len(png),
            'desktop_px': [1920,1080], 'mark_verified_by_click': True}


async def command(proc, line):
    proc.stdin.write((line + '\n').encode())
    await proc.stdin.drain()
    return json.loads(await asyncio.wait_for(proc.stdout.readline(), 15))


async def run(out, cpus, chrome, no_sandbox, repeats):
    out.mkdir(parents=True, exist_ok=True)
    tok = tiktoken.get_encoding('cl100k_base')
    baseline_bin = Path(os.environ['AX_SHIPPING_BINARY']).resolve()
    measures, discovery, fallbacks = [], [], []
    actions = ('initial', 'refresh', 'filter', 'open-shadow', 'refusal', 'outer-frame',
               'inner-frame', 'open-modal', 'close-modal+canvas', 'insert-delete')
    for repeat in range(repeats):
        async with chromium(out, cpus, chrome, no_sandbox=no_sandbox) as endpoint, cdp_connection(endpoint) as cdp:
            with fixture() as url:
                page = await cdp.page()
                async with AsyncExitStack() as stack:
                    processes = []
                    for who, executable in (('baseline', baseline_bin), ('candidate', BIN/'candidate_ax'), ('oracle', BIN/'candidate_ax')):
                        proc = await stack.enter_async_context(child([executable, endpoint], out / f'{who}.log',
                            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE))
                        assert (await asyncio.wait_for(proc.stdout.readline(), 15)).strip() == b'ready', who
                        processes.append(proc)
                    baseline, candidate, oracle = processes
                    await load(cdp, page, url)
                    infos = (await cdp.call('Target.getTargets'))['targetInfos']
                    assert sum(t['type'] == 'iframe' for t in infos) == 2, infos
                    n = await cdp.evaluate(page, "document.querySelectorAll('button,a,input').length")
                    assert n >= 200
                    receiver = ('', [], [])
                    for i, action in enumerate(actions, 1):
                        rev, lines, _ = receiver
                        async def click(label):
                            ref = ref_of(label, lines)
                            assert ref is not None, label
                            await command(candidate, 'click @' + rev + ':' + ref.removeprefix('@'))
                        if i in (2,4,6,7,8,9,10):
                            await click({2:'Refresh status',4:'open shadow Approve',6:'outer release Deploy',
                                7:'inner release Rollback',8:'Review deployment',9:'Close review',10:'Queue deployment'}[i])
                        elif i == 3:
                            ref = ref_of('Filter jobs', lines)
                            await command(candidate, f'fill {ref} rolling')
                            assert await cdp.evaluate(page, "document.querySelector('#filter').value") == 'rolling'
                            await cdp.evaluate(page,"document.querySelector('#flash').textContent='Filtering: rolling'")
                        elif i == 5:
                            assert all('closed shadow' not in line for line in lines)
                        if i == 9:
                            await cdp.evaluate(page,'new Promise(r => requestAnimationFrame(r))')
                            fallbacks.append(await canvas_fallback(cdp, page, lines, out))
                        await cdp.evaluate(page,'new Promise(r => requestAnimationFrame(r))')
                        observation = await command(candidate, 'delta ' + rev)
                        ship = await command(baseline, 'next')
                        fresh = await command(oracle, 'full')
                        packet, old = observation['snapshot'], ship['snapshot']
                        receiver = apply(receiver, packet)
                        same = receiver[1] == fresh['snapshot']['text'].splitlines()
                        if i == 1:
                            discovery.append({'fixture_controls':n, 'expected':LABELS,
                                'shipping': [v for v in LABELS if ref_of(v, old['text'].splitlines())],
                                'candidate': [v for v in LABELS if ref_of(v, receiver[1])]})
                        base_wire, wire = compact(old), compact(packet)
                        measures.append({'run':repeat+1, 'step':i, 'action':action, 'depends_on_prior':i>1,
                            'baseline': {'bytes':len(base_wire.encode()), 'tokens':len(tok.encode_ordinary(base_wire)), 'ms':ship['elapsed_ms']},
                            'candidate': {'bytes':len(wire.encode()), 'tokens':len(tok.encode_ordinary(wire)), 'ms':observation['elapsed_ms']},
                            'drift':not same, 'overlay': packet.get('o')})
                        if not same:
                            write_json(out/'drift.json', {'received':receiver[1], 'fresh':fresh['snapshot']['text'].splitlines(), 'packet':packet})
                            raise AssertionError(f'AX drift at turn {i}: {action}')
                        print(f'AX run={repeat+1} {i}/10 {action}: {observation["elapsed_ms"]:.1f} ms', flush=True)
    eligible = [r for r in measures if r['depends_on_prior']]
    reduction = 1 - sum(r['candidate']['tokens'] for r in eligible) / sum(r['baseline']['tokens'] for r in eligible)
    minimum = min(1 - r['candidate']['tokens']/r['baseline']['tokens'] for r in eligible)
    acc = {k: sum(len(d[k]) for d in discovery) / sum(len(d['expected']) for d in discovery) for k in ('shipping', 'candidate')}
    latency = {k: timing([r[k]['ms'] for r in measures]) for k in ('baseline', 'candidate')}
    drift = sum(r['drift'] for r in measures)
    gates = {'aggregate_tokens_pass':reduction >= .85,'every_stateful_turn_tokens_pass':minimum >= .55,
             'latency_pass':latency['candidate']['p95'] <= 120,'discovery_pass':acc['candidate']-acc['shipping'] >= .50,
             'no_drift_pass':drift == 0,'canvas_trigger_pass':len(fallbacks) == repeats}
    result = {'latency_ms':latency,'token_reduction':reduction,'minimum_turn_reduction':minimum,
              'discovery_accuracy':acc,'discovery_lift_pp':100*(acc['candidate']-acc['shipping']), 'drift_turns':drift,
              'gates':gates,'discovery':discovery,'canvas':fallbacks,'turns':measures}
    write_json(out/'ax.json', result)
    if not all(gates.values()):
        raise AssertionError(gates)
    return result
