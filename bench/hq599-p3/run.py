"""Run HQ #599 P3 against pinned cores; measurements never overlap by default."""
import argparse
import asyncio
import os
import platform
import re
import subprocess
from pathlib import Path

import ax
import stream
from common import version, write_json


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--cpus', required=True, help='two distinct allowed logical CPUs, e.g. 0,1')
    p.add_argument('--out', required=True, type=Path)
    p.add_argument('--chrome', default='chromium')
    p.add_argument('--ax-repeats', type=int, default=3)
    p.add_argument('--only', choices=('all', 'stream', 'ax'), default='all')
    p.add_argument('--no-chrome-sandbox', action='store_true', help='only for this isolated loopback benchmark')
    args = p.parse_args()
    if not re.fullmatch(r'\d+,\d+',args.cpus) or args.ax_repeats < 1:
        p.error('supply two CPU IDs and at least one repeat')
    selected = set(map(int,args.cpus.split(',')))
    if len(selected) != 2 or not selected <= os.sched_getaffinity(0):
        p.error(f'invalid CPU affinity; allowed CPUs: {sorted(os.sched_getaffinity(0))}')
    for cpu in selected:
        siblings = Path(f'/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list')
        if siblings.exists() and siblings.read_text().strip() != str(cpu):
            print(f'CPU {cpu} thread siblings: {siblings.read_text().strip()}',flush=True)
    os.sched_setaffinity(0,selected)
    args.out.mkdir(parents=True,exist_ok=True)
    info = subprocess.check_output(['lscpu'],text=True)
    write_json(args.out/'environment.json', {'os':platform.platform(),'cpus':sorted(selected),
        'lscpu':info,'cpu_max':Path('/sys/fs/cgroup/cpu.max').read_text().strip(),
        'memory_max':Path('/sys/fs/cgroup/memory.max').read_text().strip(),
        'chromium':version(args.chrome),'ffmpeg_cli':version('ffmpeg','-version'),
        'sway':version('sway'),'wayvnc':subprocess.check_output(['wayvnc','--version'],text=True,stderr=subprocess.STDOUT).splitlines(),
        'python':platform.python_version(),'code_commit':subprocess.check_output(['git','rev-parse','HEAD'],text=True).strip(),
        'axis':args.only,'ax_repeats':args.ax_repeats,'chrome_no_sandbox':args.no_chrome_sandbox})
    if args.only in ('all','stream'):
        asyncio.run(stream.capture(args.out/'trace',args.cpus,args.chrome,args.no_chrome_sandbox))
        asyncio.run(stream.live_rfb(args.out/'rfb',args.cpus,args.chrome,args.no_chrome_sandbox))
        stream.score(args.out,args.out/'trace')
    if args.only in ('all','ax'):
        asyncio.run(ax.run(args.out/'ax',args.cpus,args.chrome,args.no_chrome_sandbox,args.ax_repeats))


if __name__ == '__main__':
    main()
