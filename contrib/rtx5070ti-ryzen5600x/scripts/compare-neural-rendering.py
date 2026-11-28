"""Compares the DLSS 5 settings timed by measure-neural-rendering.ps1.

Usage: python compare-neural-rendering.py [neural-<date>.csv] [victory log] [--at 28,36,45]
         [--optiscaler DIR]
Without arguments: the newest measurement under <repo>/neural-measurements and the game log that
covers it (%LOCALAPPDATA%/victory/logs).

Only the time after each switch has settled counts, from the log's once-a-second lines:
  fps      frames the game renders per second (frame generation not counted)
  wait     how long the submitting thread stood waiting for the card, ms per frame
  read     of that, the part spent on title reads of memory the card writes, ms per frame
  calls    list calls per frame (median): the scene's own weight

Standing still, the scene's weight still moves by itself (traffic, people, time of day): in one run
it swung between ~26k and ~50k calls per frame within seconds. So besides the plain averages each
setting gets a straight-line fit of frame time and wait against calls per frame, read at the same
scene weights for all of them (--at, thousands of calls; default the 15th, 50th and 85th percentile
of the whole run), with the fit's standard error.
"""
import argparse
import csv
import glob
import math
import os
import re
import statistics as st
from datetime import datetime, timedelta, timezone

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, '..', '..', '..'))
LOGS = os.path.join(os.environ.get('LOCALAPPDATA', ''), 'victory', 'logs')
ANSI = re.compile(r'\x1b\[[0-9;]*m')
STAMP = re.compile(r'^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?)Z')
PAT = {
    'frames': re.compile(r'frame_times: frame times: (\d+) frames, median ([\d.]+) ms'),
    'card': re.compile(r"card's clock per frame: nothing of ours queued ([\d.]+) ms \(the card about (\d+)% busy.*?stood waiting for the card ([\d.]+) ms"),
    'settle': re.compile(r'by what settled: .*?title memory read ([\d.]+)'),
    'thin': re.compile(r'list::thin: list calls translated .*?: (\d+) in ([\d.]+) ms'),
}
MODEL = re.compile(r'^\[(\d\d:\d\d:\d\d)\.\d+\] \[I\] DlssNr_Dx12::Dispatch DLSS-NR (?:composition: .*?model (\d+x\d+)|running at (\d+x\d+).*?(own compute queue)?$)')


def utc(s):
    s = s.strip().rstrip('Z')
    s = re.sub(r'(\.\d{6})\d*', r'\1', s)
    s = re.sub(r'[+-]\d\d:\d\d$', '', s)
    return datetime.fromisoformat(s).replace(tzinfo=timezone.utc)


def seconds(path, t0, t1):
    """The log's once-a-second lines between t0 and t1, one dict per second."""
    blocks, cur = [], {}
    with open(path, 'r', encoding='utf-8', errors='replace') as fh:
        for line in fh:
            if 'INFO' not in line:
                continue
            line = ANSI.sub('', line)
            m = STAMP.match(line)
            if not m:
                continue
            for k, p in PAT.items():
                mm = p.search(line)
                if not mm:
                    continue
                t = utc(m.group(1))
                if t0 <= t <= t1:
                    if k in cur:
                        blocks.append(cur)
                        cur = {}
                    cur[k] = tuple(float(g) for g in mm.groups())
                    if k == 'frames':
                        cur['t'] = t
                break
    if cur:
        blocks.append(cur)
    # A second with under 5 frames is a hitch (or a menu), not the setting.
    return [b for b in blocks if 't' in b and all(k in b for k in PAT) and b['frames'][0] >= 5]


def line_fit(pts):
    n = len(pts)
    if n < 4:
        return None
    mx = sum(p[0] for p in pts) / n
    my = sum(p[1] for p in pts) / n
    sxx = sum((p[0] - mx) ** 2 for p in pts)
    if sxx == 0:
        return None
    b = sum((p[0] - mx) * (p[1] - my) for p in pts) / sxx
    a = my - b * mx
    s2 = sum((p[1] - (a + b * p[0])) ** 2 for p in pts) / (n - 2)
    return lambda x0: (a + b * x0, math.sqrt(s2 * (1 / n + (x0 - mx) ** 2 / sxx)))


def optiscaler_notes(odir, windows):
    """Model sizes per setting from OptiScaler.log (it has local times only), and live keys it refused."""
    path = os.path.join(odir, 'OptiScaler.log')
    seen, refused = {}, set()
    if not os.path.isfile(path):
        return seen, refused
    with open(path, 'r', encoding='utf-8', errors='replace') as fh:
        lines = fh.readlines()
    for ln in lines:
        if 'dlssnr-set.txt: unknown key' in ln:
            refused.add(ln.split('unknown key', 1)[1].strip())
    for name, a, b in windows:
        for ln in lines:
            m = MODEL.match(ln)
            if m and a <= m.group(1) <= b:
                what = m.group(2) or (m.group(3) + (' async' if m.group(4) else ''))
                seen.setdefault(name, {}).setdefault(what, 0)
                seen[name][what] += 1
    return seen, refused


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('marks', nargs='?')
    ap.add_argument('log', nargs='?')
    ap.add_argument('--at', default='')
    ap.add_argument('--optiscaler', default=os.path.join(REPO, 'optiscaler-dlss5'))
    o = ap.parse_args()
    marks = o.marks or max(glob.glob(os.path.join(REPO, 'neural-measurements', 'neural-*.csv')), key=os.path.getmtime)
    with open(marks, newline='', encoding='ascii') as fh:
        rows = list(csv.DictReader(fh))
    if not rows:
        raise SystemExit(f'{marks}: no setting was measured')
    first, last = utc(rows[0]['start_utc']), utc(rows[-1]['end_utc'])
    log = o.log
    if not log:
        cands = [p for p in glob.glob(os.path.join(LOGS, 'victory-*.log'))
                 if datetime.fromtimestamp(os.path.getctime(p), timezone.utc) <= first + timedelta(seconds=5)
                 and datetime.fromtimestamp(os.path.getmtime(p), timezone.utc) >= last - timedelta(seconds=5)]
        if not cands:
            raise SystemExit('No game log covers this measurement; pass its path.')
        log = max(cands, key=os.path.getctime)
    print(f'measurement: {marks}\nlog:         {log}\n')
    all_s = seconds(log, first, last)
    local = datetime.now().astimezone().tzinfo

    by, windows = {}, []
    for r in rows:
        t0, t1 = utc(r['measured_from_utc']), utc(r['end_utc'])
        d = by.setdefault(r['setting'], {'s': [], 'runs': 0})
        d['s'] += [b for b in all_s if t0 <= b['t'] <= t1]
        d['runs'] += 1
        windows.append((r['setting'], t0.astimezone(local).strftime('%H:%M:%S'), t1.astimezone(local).strftime('%H:%M:%S')))
    models, refused = optiscaler_notes(o.optiscaler, windows)

    print(f"{'setting':<17}{'runs':>5}{'secs':>6}{'fps':>7}{'vs off':>8}{'wait':>7}{'read':>7}{'calls':>8}  model")
    ref = None
    for name, d in by.items():
        s = d['s']
        if not s:
            print(f'{name:<17} no log lines in its time')
            continue
        fps = sum(b['frames'][0] for b in s) / len(s)
        if name == 'off':
            ref = fps
        vs = f'{100 * (fps / ref - 1):+.1f}%' if ref else ''
        wait = sum(b['card'][2] for b in s) / len(s)
        read = sum(b['settle'][0] for b in s) / len(s)
        calls = st.median(b['thin'][0] for b in s)
        m = ', '.join(f'{k} ({v})' for k, v in models.get(name, {}).items()) or '-'
        print(f'{name:<17}{d["runs"]:>5}{len(s):>6}{fps:>7.2f}{vs:>8}{wait:>7.1f}{read:>7.1f}{calls / 1000:>7.1f}k  {m}')

    if o.at:
        at = [float(x) for x in o.at.split(',')]
    else:
        cs = sorted(b['thin'][0] / 1000 for b in all_s)
        at = [round(cs[int(q * (len(cs) - 1))]) for q in (0.15, 0.5, 0.85)] if cs else []
    print('\nAt the same scene weight (straight-line fit per setting on calls per frame):')
    print(f"{'setting':<17}" + ''.join(f'{f"{x:g}k calls":>34}' for x in at))
    for name, d in by.items():
        ft = line_fit([(b['thin'][0] / 1000, 1000 / b['frames'][0]) for b in d['s']])
        wt = line_fit([(b['thin'][0] / 1000, b['card'][2]) for b in d['s']])
        if not ft:
            continue
        cells = []
        for x in at:
            ms, se = ft(x)
            cells.append(f'{1000 / ms:5.1f} fps ({ms:5.1f}+-{se:3.1f} ms) wait {wt(x)[0]:4.1f}')
        print(f'{name:<17}' + ''.join(f'{c:>34}' for c in cells))
    if refused:
        print('\nOptiScaler refused these live keys (that setting stayed as the one before): ' + ', '.join(sorted(refused)))


if __name__ == '__main__':
    main()
