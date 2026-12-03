import json
import unittest
from itertools import permutations

import numpy as np

from ax import apply, diff
from stream import Hybrid, Stills, events


class DiffContract(unittest.TestCase):
    def test_roundtrip_reorder_replace_insert_and_remove(self):
        start = [(1, 'one'), (2, 'two'), (3, 'three')]
        state = apply((0, []), diff(None, start, 1))
        for order in permutations([(1, 'one'), (2, 'new two'), (4, 'four')]):
            record = json.loads(json.dumps(diff(start, order, 2)))
            self.assertEqual(apply(state, record), (2, [line for _, line in order]))
            with self.assertRaises(ValueError):
                apply((0, []), record)


class StreamingContract(unittest.TestCase):
    def test_native_stills_keep_exact_rgb(self):
        pixels = np.random.default_rng(42).integers(0, 256, (27, 21, 3), dtype=np.uint8)
        for fmt in ('png', 'qoi', 'webp'):
            with self.subTest(fmt=fmt):
                c = Stills(fmt)
                self.assertTrue(np.array_equal(c.decode(c.encode(pixels)), pixels))

    def test_no_packet_leaves_last_painted_frame(self):
        h = Hybrid('qoi')
        h.displayed = np.ones_like(h.fb)
        image, wire_bytes = h.decode('skip', [])
        self.assertIs(image, h.displayed)
        self.assertEqual(wire_bytes, 0)

    def test_quiet_repair_is_one_shot_even_with_duplicate_damage(self):
        h = Hybrid('qoi')
        frames = [dict(present_ns=t, refined=boxes, regime='scroll') for t, boxes in
                  [(0, [(0,0,1800,1020)]), (16_000_000, [(0,0,1800,1020)]),
                   (33_000_000, []), (50_000_000, []), (200_000_000, [])]]
        out = []
        for record in events(frames, h, {'scroll':(0,80_000_000,0), 'settle':(80_000_000,220_000_000,0)}):
            out.append(record)
            if record['present_ns'] == 16_000_000:
                h.video = object()
            if record.get('repair'):
                h.video = None
        self.assertEqual([(r['present_ns'],r['regime']) for r in out if r.get('repair')],
                         [(16_000_000 + Hybrid.GAP_NS, 'settle')])


if __name__ == '__main__':
    unittest.main()
