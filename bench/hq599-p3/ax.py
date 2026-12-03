"""Flattened CDP AX benchmark and exact-diff receiver for the local fixture."""
import asyncio
import base64
import difflib
import io
import json
from time import perf_counter

import tiktoken
from PIL import Image, ImageDraw

from common import BIN, cdp_connection, child, chromium, compact, fixture, load, timing, write_json

CONTROLS = set('button link textbox searchbox checkbox radio combobox listbox option menuitem '
               'menuitemcheckbox menuitemradio tab switch slider spinbutton treeitem'.split())
STRUCTURE = set('heading img Canvas dialog alert table row cell list listitem navigation main form Iframe'.split())
SHOWN = CONTROLS | STRUCTURE
GROUPS = {label: [f'{label} {verb}' for verb in verbs] for label, verbs in (
    ('open shadow', ('Approve', 'Retry', 'Hold')), ('closed shadow', ('Approve', 'Retry', 'Hold')),
    ('outer release', ('Deploy', 'Rollback', 'Status')), ('inner release', ('Deploy', 'Rollback', 'Status')),
)}
CANVAS_TASK = 'Release chart: inspect saturation'


def value(node, name):
    return node.get(name, {}).get('value', '')


class Flattened:
    def __init__(self, cdp, page):
        self.cdp, self.page = cdp, page
        self.sessions, self.pending = {}, set()
        self.errors = []
        self.cdp.listeners.append(self.event)
        self.ordinals = {}

    async def attach_descendants(self, session):
        await self.cdp.call('Target.setAutoAttach', {'autoAttach': True, 'flatten': True,
                    'waitForDebuggerOnStart': False, 'filter': [{'type': 'iframe'}]}, session)

    def event(self, event):
        p = event.get('params', {})
        match event['method']:
            case 'Target.attachedToTarget' if p['targetInfo']['type'] == 'iframe':
                session = p['sessionId']
                self.sessions[session] = event['sessionId']
                task = asyncio.create_task(self.attach_descendants(session))
                self.pending.add(task)
                def completed(t):
                    self.pending.discard(t)
                    if (err := t.exception()) is not None and session in self.sessions:
                        self.errors.append(err)
                task.add_done_callback(completed)
            case 'Target.detachedFromTarget':
                self.sessions.pop(p['sessionId'], None)

    async def settle(self):
        while self.pending:
            await asyncio.wait(tuple(self.pending))
        if self.errors:
            raise self.errors[0]

    async def extract(self):
        await self.settle()
        topology = dict(self.sessions)
        cdp = self.cdp
        session_ids = [self.page, *topology]

        async def frames(session):
            root = (await cdp.call('Page.getFrameTree', session=session))['frameTree']
            def local(tree):
                yield tree['frame']
                for sub in tree.get('childFrames', ()):
                    yield from local(sub)
            return list(local(root))

        local = dict(zip(session_ids, await asyncio.gather(*(frames(s) for s in session_ids))))
        async def extract_frame(session, f, parent):
            calls = [cdp.call('Accessibility.getFullAXTree', {'frameId': f['id']}, session)]
            if parent:
                calls.append(cdp.call('DOM.getFrameOwner', {'frameId': f['id']}, parent))
            ax, *owner = await asyncio.gather(*calls)
            return (f, ax['nodes'], (parent, owner[0]['backendNodeId']) if owner else None)

        data = await asyncio.gather(*(extract_frame(s, f, topology.get(s) if i == 0 else s)
                            for s, fs in local.items() for i, f in enumerate(fs)))
        if topology != self.sessions:
            raise RuntimeError('frame targets changed during extraction; cannot diff this observation')
        frame_map = {f['id']: (f, nodes) for f, nodes, _ in data}
        children = {owner: f['id'] for f, _, owner in data if owner}
        root_session = {f['id']: s for s, fs in local.items() for f in fs}
        seen_frames, records, refs = set(), [], {}

        def visit_frame(fid, depth=0):
            if fid in seen_frames:
                raise RuntimeError(f"frame {fid} appeared more than once in flattened AX")
            f, nodes = frame_map[fid]
            seen_frames.add(fid)
            doc = (fid, f['loaderId'])
            lookup = {n['nodeId']:n for n in nodes}
            if not nodes:
                return
            stack = [(nodes[0], depth, False)]
            while stack:
                n, d, in_field = stack.pop()
                role, name = value(n, 'role'), str(value(n, 'name')).strip()[:160]
                dom_id = n.get('backendDOMNodeId')
                properties = {p['name']:p['value'].get('value') for p in n.get('properties', ())}
                if not n['ignored'] and (role in SHOWN or
                                         (role == 'StaticText' and name and not in_field)):
                    key = (*doc, n['nodeId'])
                    ref = self.ordinals.setdefault(key, len(self.ordinals) + 1)
                    state = ' '.join(f'[{k}={properties[k]}]' for k in
                        ('checked','selected','disabled','expanded','pressed')
                        if properties.get(k) in (True, 'true', 'mixed'))
                    line = f'{"  "*d}- {role}' + (f' {compact(name)}' if name else '')
                    if state:
                        line += ' ' + state
                    if role in CONTROLS and dom_id is not None:
                        line += f' [@e{ref}]'
                        refs[name] = (root_session[fid], dom_id, fid, f['loaderId'])
                    records.append((ref, line))
                    d += 1
                if role == 'Iframe' and (kid := children.get((root_session[fid], dom_id))):
                    visit_frame(kid, d)
                in_field = (in_field or role in {'textbox', 'searchbox', 'spinbutton'} or
                            (role == 'combobox' and properties.get('editable') == 'plaintext'))
                stack.extend((lookup[i], d, in_field) for i in reversed(n.get('childIds', ())) if i in lookup)

        visit_frame(local[self.page][0]['id'])
        # An ARIA modal can make an iframe owner inaccessible. Omit its subtree only then.
        if seen_frames != frame_map.keys() and not any('dialog' in line for _, line in records):
            raise RuntimeError(f'unjoined frame trees: {frame_map.keys() - seen_frames}')
        return records, refs, {fid: len(nodes) for fid, (_, nodes) in frame_map.items()}


def diff(old, new, revision):
    if old is None:
        return {'rev': revision, 'mode': 'full', 'text': [line for _, line in new]}
    # Changed lines compare distinct; stable refs prevent row insertions renumbering controls.
    match = difflib.SequenceMatcher(None, old, new, autojunk=False)
    edits = [[i, i2-i, [line for _, line in new[j:j2]]]
             for op, i, i2, j, j2 in match.get_opcodes() if op != 'equal']
    return {'rev': revision, 'base': revision-1, 'mode': 'diff', 'splice': edits}


def apply(state, message):
    rev, text = state
    if message['mode'] == 'full':
        return message['rev'], message['text']
    if message['base'] != rev or message['rev'] != rev + 1:
        raise ValueError('diff base does not match; reset with full snapshot')
    text = list(text)
    for i, remove, insert in reversed(message['splice']):
        if i < 0 or remove < 0 or i + remove > len(text):
            raise ValueError('invalid splice')
        text[i:i+remove] = insert
    return message['rev'], text


async def click_ax(cdp, ref):
    session, backend, frame, loader = ref
    r = await cdp.call('Page.getFrameTree', session=session)
    main = r['frameTree']['frame']
    if (frame, loader) != (main['id'], main['loaderId']):
        raise ValueError('stale fixture ref')
    target = await cdp.call('DOM.resolveNode', {'backendNodeId': backend}, session)
    await cdp.call('Runtime.callFunctionOn', {'objectId': target['object']['objectId'],
        'functionDeclaration': 'function () { this.click() }'}, session)


async def canvas_fallback(cdp, page, refs, out):
    if CANVAS_TASK in refs:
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


async def run(out, cpus, chrome, no_sandbox, repeats):
    out.mkdir(parents=True, exist_ok=True)
    tok = tiktoken.get_encoding('cl100k_base')
    measures, discovery, fallbacks = [], [], []
    for repeat in range(repeats):
        async with chromium(out, cpus, chrome, no_sandbox=no_sandbox) as endpoint, cdp_connection(endpoint) as cdp:
            with fixture() as url:
                page = await cdp.page()
                unified = Flattened(cdp, page)
                await unified.attach_descendants(page)
                await load(cdp, page, url)
                if len(unified.sessions) != 2 or page not in unified.sessions.values() or not (
                    set(unified.sessions) & set(unified.sessions.values())):
                    raise AssertionError(f'not two levels of OOPIFs: {unified.sessions}')
                labels = [v for group in GROUPS.values() for v in group]
                naive_lookup = await cdp.evaluate(page,
                    "Array.from(document.querySelectorAll('button'), b => b.textContent)")
                n = await cdp.evaluate(page, "document.querySelectorAll('button,a,input').length")
                assert n >= 200
                async with child([BIN / 'shipping_ax', endpoint], out / 'shipping_ax.log',
                     stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE) as baseline:
                    if (await asyncio.wait_for(baseline.stdout.readline(), 10)).strip() != b'ready':
                        raise RuntimeError('shipping AX did not start')
                    previous, receiver, refs = None, (0, []), {}
                    for i, action in enumerate(('initial','refresh','filter','open-shadow','closed-shadow',
                                  'outer-frame','inner-frame','open-modal','close-modal+canvas','insert-delete'), 1):
                        if i in (2,4,5,6,7,8,10):
                            await click_ax(cdp, refs[{2:'Refresh status',4:'open shadow Approve',
                                5:'closed shadow Retry',6:'outer release Deploy',7:'inner release Rollback',
                                8:'Review deployment',10:'Queue deployment'}[i]])
                        elif i == 3:
                            await cdp.evaluate(page,"document.querySelector('#filter').focus()")
                            await cdp.call('Input.insertText', {'text': 'rolling'}, page)
                            await cdp.evaluate(page,"document.querySelector('#flash').textContent='Filtering: rolling'")
                        elif i == 9:
                            await click_ax(cdp, refs['Close review'])
                            await cdp.evaluate(page,'new Promise(r => requestAnimationFrame(r))')
                            _, restored_refs, _ = await unified.extract()
                            fallbacks.append(await canvas_fallback(cdp, page, restored_refs, out))
                        await cdp.evaluate(page,'new Promise(r => requestAnimationFrame(r))')
                        baseline.stdin.write(b'next\n')
                        await baseline.stdin.drain()
                        ship = json.loads(await asyncio.wait_for(baseline.stdout.readline(), 10))
                        old = ship['snapshot']
                        t0 = perf_counter()
                        records, refs, frames = await unified.extract()
                        t1 = perf_counter()
                        packet = diff(previous, records, i)
                        encoded = compact(packet)
                        t2 = perf_counter()
                        receiver = apply(receiver, json.loads(encoded))
                        fresh, _, _ = await unified.extract()
                        same = receiver[1] == [line for _, line in fresh]
                        if i == 1:
                            discovery.append({'fixture_controls':n, 'expected':labels, 'frame_node_counts':sorted(frames.values()),
                                'naive': [v for v in labels if v in naive_lookup],
                                'shipping': [v for v in labels if f'"{v}"' in old['text']],
                                'unified': [v for v in labels if v in refs],
                                'by_surface': {k: [len(set(v) & set(b)), len(v)] for k, v in GROUPS.items() for b in [refs]}})
                        base_wire = compact(old)
                        measures.append({'run':repeat+1, 'step':i, 'action':action, 'depends_on_prior':i>1,
                            'baseline': {'bytes':len(base_wire.encode()), 'tokens':len(tok.encode_ordinary(base_wire)),
                                  'ms':ship['elapsed_ms']},
                            'candidate': {'bytes':len(encoded.encode()), 'tokens':len(tok.encode_ordinary(encoded)),
                                'full_tokens':len(tok.encode_ordinary(compact(diff(None, records, i)))),
                                'extraction_ms':(t1-t0)*1000, 'diff_wire_ms':(t2-t1)*1000, 'ms':(t2-t0)*1000},
                            'drift':not same, 'visible_refs':len(refs), 'frame_count':len(frames)})
                        previous = records
                        print(f'AX run={repeat+1} {i}/10 {action}: {measures[-1]["candidate"]["ms"]:.1f} ms', flush=True)
    eligible = [r for r in measures if r['depends_on_prior']]
    fraction = 1 - sum(r['candidate']['tokens'] for r in eligible) / sum(r['baseline']['tokens'] for r in eligible)
    minimum_turn_savings = min(1 - r['candidate']['tokens']/r['baseline']['tokens'] for r in eligible)
    acc = {k: sum(len(d[k]) for d in discovery) / sum(len(d['expected']) for d in discovery)
           for k in ('naive', 'shipping', 'unified')}
    latency = {k: timing([r[k]['ms'] for r in measures]) for k in ('baseline', 'candidate')}
    drift = sum(r['drift'] for r in measures)
    gates = {'aggregate_tokens_pass': fraction >= .55, 'every_stateful_turn_tokens_pass': minimum_turn_savings >= .55, 'latency_pass':latency['candidate']['p95'] <= 120,
             'latency_kill':latency['candidate']['p95'] > 300, 'discovery_pass':acc['unified']-acc['naive'] >= .20,
             'no_drift_pass':drift == 0, 'canvas_trigger_pass':len(fallbacks) == repeats}
    result = {'latency_ms':latency,'token_reduction':fraction,'minimum_turn_reduction':minimum_turn_savings,
         'discovery_accuracy':acc,'discovery_lift_pp':100*(acc['unified']-acc['naive']), 'drift_turns':drift,
         'gates':gates,'discovery':discovery,'canvas':fallbacks,'turns':measures}
    write_json(out / 'ax.json', result)
    return result
