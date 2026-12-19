#!/usr/bin/env python3
"""Compare independent CLI runs without pooling or discarding timing outliers."""
import argparse
import json
import re
from pathlib import Path

import session_bytes_348 as headless
import session_frames_348 as frames
import session_journal_348 as journal
import session_order_348 as order
import session_terminal_bytes_348 as terminal


def print_order(path):
    rows = [json.loads(line) for line in path.read_bytes().splitlines()]
    selected = []
    for i, row in enumerate(rows):
        if row['type'] == 'attachment':
            selected.append((i, row['attachment']['type']))
        elif row['type'] in ('user', 'api-request-shape', 'api-request', 'api-request-blob', 'assistant'):
            selected.append((i, row['type']))
    return selected


def draw_stats(root):
    result = {}
    for role in ('native', 'lingxi'):
        data = [p.read_bytes() for p in (root / role / 'captures').glob('*/terminal.raw')]
        assert data
        result[role] = {
            'bytes': sum(map(len, data)),
            'clears': sum(s.count(b'\x1b[K') for s in data),
            'cursor_moves': sum(len(re.findall(rb'\x1b\[[0-9;]*[ABCDGH]', s)) for s in data),
            'style_commands': sum(len(re.findall(rb'\x1b\[[0-9;]*m', s)) for s in data),
        }
    return result


def audit(paths):
    printed, named, generated, manual, auto, controlled = paths
    ui = frames.audit(paths[1:])
    counts = ui['counts']
    data = {'sources': [p.name for p in paths], 'binaries': ui['binaries'], 'frames': counts}
    checks = {}
    for key in ('footer', 'conversation', 'effort', 'auto_notice'):
        checks[key] = counts[key] == counts['active']
    for key in ('startup_controls', 'restore_controls', 'exit_with_product_command'):
        checks[key] = counts[key] == counts['pty']
    checks['terminal'] = counts['diagnostics'] == 0 and counts['terminal_mode'] == counts['frames']
    data['draw'] = {p.name: draw_stats(p) for p in (named, generated)}
    records = order.audit(paths[1:])
    checks['headers'] = records['counts']['interactive'] == records['counts']['matching_metadata']
    data['titles'] = {}
    for case, pair in records['files'].items():
        if not case.startswith(generated.name + '/'):
            continue
        hashes = [pair[s]['hashes'].get('ai-title', []) for s in ('native', 'lingxi')]
        data['titles'][case] = {
            'counts': list(map(len, hashes)), 'positions': pair['metadata'].get('generated_title_positions'),
            'content': all(hashes) and len(set(hashes[0] + hashes[1])) == 1,
            'literal': hashes[0] == hashes[1],
        }
    checks['one_product_title'] = len(data['titles']) == 3 and all(
        t['content'] and t['counts'][1] == 1 for t in data['titles'].values())
    result = headless.compare(printed / 'native', printed / 'lingxi')
    assert result['lingxi_sha256'] == ui['binaries']['lingxi']
    s = data['print'] = result['summary']
    checks['print'] = (s['message_arrays'] == s['product_bodies_equal'] == 16 and
                       s['shared_rows_equal'] == s['chain_rows'] > 0)
    lanes = [dict(headless.files(printed / role)) for role in ('native', 'lingxi')]
    data['attachment_order'] = {}
    for key in ('main', 'tool', 'array', 'compact'):
        a, b = [print_order(files[key]) for files in lanes]
        def first_turn(items):
            names = [kind for _, kind in items]
            return names[:names.index('assistant') + 1]
        data['attachment_order'][key] = {
            'native': a, 'lingxi': b, 'first_turn_equal': first_turn(a) == first_turn(b),
        }
        checks[key + '_order'] = ([k for _, k in a] == [k for _, k in b]
                                  and any(k == 'session_context' for _, k in b))
    data['read'] = {}
    for label, path in [('manual', manual), ('auto', auto), ('controlled', controlled)]:
        pair = journal.compare(path)['tool']
        schedules = [journal.verify_read_schedule(path / role, require_receipt=path == controlled)
                     for role in ('native', 'lingxi')]
        checks[label] = pair['same_reconstructed_history'] and all(
            pair[r]['body_digests'] == pair[r]['expanded_chains'] == 3 and not pair[r]['missing_references']
            for r in ('native', 'lingxi'))
        def read_batch(role):
            rows = [json.loads(line) for line in dict(headless.files(path / role))['tool'].read_bytes().splitlines()]
            kinds = {'file-history-snapshot', 'user', 'attachment', 'tools-used', 'api-request-shape',
                     'api-request', 'api-request-blob', 'assistant'}
            return [row['type'] for row in rows if row['type'] in kinds]
        left, right = map(read_batch, ('native', 'lingxi'))
        data['read'][label] = {
            'schedules': schedules, 'journal_equal': not pair['product_differences'],
            'native': left, 'lingxi': right, 'batch_equal': left == right,
        }
    for path in paths[1:]:
        summary = terminal.compare(path)['summary']
        checks[path.name + '_payloads'] = (summary['requests'] == summary['product_bodies'] and
                                           summary['shared_rows'] == summary['chain_rows'] and
                                           summary['auxiliary'] == summary['product_auxiliary'])
    strict = (all(checks.values()) and all(t['literal'] for t in data['titles'].values())
              and all(v['journal_equal'] and v['batch_equal'] for v in data['read'].values()))
    return dict(data, checks=checks, passed=all(checks.values()), strict_order_equal=strict)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--round', type=Path, nargs=6, action='append', required=True,
                        metavar=('PRINT', 'NAMED', 'UNNAMED', 'MANUAL', 'AUTO', 'CONTROLLED'))
    parser.add_argument('--require-strict-order', action='store_true')
    args = parser.parse_args()
    roots = [p.resolve() for group in args.round for p in group]
    if len(roots) != len(set(roots)):
        parser.error('each capture directory must be distinct')
    results = [audit(group) for group in args.round]
    assert all(r['binaries'] == results[0]['binaries'] for r in results)
    print(json.dumps(results, ensure_ascii=False, indent=2))
    gate = 'strict_order_equal' if args.require_strict_order else 'passed'
    raise SystemExit(0 if all(r[gate] for r in results) else 1)
