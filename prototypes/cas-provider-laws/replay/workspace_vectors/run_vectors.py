import argparse
import json
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile


CUT_FIELDS = ('request', 'revision', 'previous', 'tree')
RECEIPT_FIELDS = (*CUT_FIELDS, 'generation')


def equal(label, actual, expected):
    if actual != expected:
        raise ValueError(f'{label}: expected {expected!r}, got {actual!r}')


def project(raw, fields):
    return {key: raw[key] for key in fields}


class Worker:
    def __init__(self, binary, directory):
        self.binary, self.directory = binary, directory
        self.start('fresh')

    def start(self, mode):
        self.process = subprocess.Popen(
            [self.binary, self.directory, mode], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, text=True, encoding='utf-8',
        )

    def ask(self, op, **args):
        self.process.stdin.write(json.dumps({'op': op, **args}) + '\n')
        self.process.stdin.flush()
        if not select.select([self.process.stdout], [], [], 30)[0]:
            raise ValueError(f'worker timed out during {op}')
        line = self.process.stdout.readline()
        if not line:
            raise ValueError(f'worker exited during {op} (status {self.process.wait(timeout=5)})')
        reply = json.loads(line)
        if 'error' in reply:
            raise ValueError(f'workspace {op}: {reply["error"]}')
        return reply['ok']

    def stop(self, kill=False):
        if self.process.poll() is None:
            if kill:
                self.process.kill()
            self.process.stdin.close()
        else:
            self.process.stdin.close()
        try:
            status = self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
            raise ValueError('worker failed to shut down')
        finally:
            self.process.stdout.close()
        if kill:
            equal('worker crash exit', status, -signal.SIGKILL)


class Trace:
    def __init__(self, worker, case):
        self.worker = worker
        self.mode, self.allow_mixed = case['mode'], case['allow_mixed']
        self.cuts, self.local_receipts, self.hosted_receipts = {}, {}, {}
        initial = worker.ask('inspect')
        equal('initial workspace state', project(initial, ('local', 'live', 'pending', 'revision')), {
            'local': {'generation': 0, 'tree': 0}, 'live': 0, 'pending': None, 'revision': 0,
        })
        self.hosted = {'generation': 0, 'tree': 0}
        self.hosted_cid = initial['local_cid']

    def cut(self, raw):
        request = raw['request']
        immutable = {key: value for key, value in raw.items() if key != 'receipt'}
        if request not in self.cuts:
            rank = len(self.cuts) + 1
            equal('workspace frozen layer', raw['frozen_layer'], rank)
            equal('workspace successor layer', raw['next_layer'], rank + 1)
            self.cuts[request] = rank, immutable
        rank, before = self.cuts[request]
        equal('persisted cut identity', immutable, before)
        return {**project(raw, CUT_FIELDS), 'cut': rank}

    def receipt(self, raw):
        saved = raw['receipt']
        if saved is None:
            return None
        cut = self.cut(raw)
        equal('DRISL receipt replay', saved['wire'], self.local_receipts.setdefault(cut['request'], saved['wire']))
        return {**project(saved, RECEIPT_FIELDS), 'cut': cut['cut']}

    def state(self):
        actual = self.worker.ask('inspect')
        pending = actual['pending']
        return {
            **project(actual, ('local', 'live')),
            'hosted': self.hosted.copy(),
            'pending': None if pending is None else {**self.cut(pending), 'successor': pending['next_layer']},
        }

    def apply(self, step):
        op = step['op']
        if op == 'write':
            return self.worker.ask(op, value=step['value'])['outcome'], None
        if op == 'crash':
            before = self.worker.ask('inspect')
            if step.get('sync', True):
                self.worker.ask('sync')
            self.worker.stop(kill=True)
            self.worker.start('reopen')
            after = self.worker.ask('inspect')
            if after.pop('fence') <= before.pop('fence'):
                raise ValueError('reopen did not acquire a new workspace writer fence')
            equal('workspace state across SIGKILL', after, before)
            return 'reopened', None

        request = step['request']
        if op == 'freeze':
            durability = step['durability']
            if not self.allow_mixed and durability != self.mode:
                return 'mode_denied', None
            reply = self.worker.ask(op, request=request, durability=durability)
            if 'cut' in reply:
                self.cut(reply['cut'])
                return reply['outcome'], self.receipt(reply['cut'])
            return reply['outcome'], None

        if op not in ('finalize', 'retry', 'ack'):
            raise ValueError(f'unsupported operation {op!r}')
        raw = self.worker.ask('cut', request=request)
        if raw is None:
            return 'missing', None
        cut = self.cut(raw)
        saved = self.hosted_receipts.get(request)
        if op == 'ack':
            if saved is None:
                return 'missing', None
            expected, pin = saved
            reply = self.worker.ask(op, request=request, pin=pin, generation=expected['generation'])
            if 'cut' not in reply:
                return reply['outcome'], None
            receipt = self.receipt(reply['cut'])
            equal('ACK result versus hosted ticket', receipt, expected)
            return 'replayed' if raw['receipt'] else reply['outcome'], receipt
        if raw['durability'] != 'hosted':
            return 'missing', None
        if op == 'retry':
            reply = self.worker.ask('freeze', request=request, durability='hosted')
            equal('workspace snapshot retry', reply['outcome'], 'replayed' if raw['receipt'] else 'frozen')
            equal('workspace retry cut', self.cut(reply['cut']), cut)
            if raw['receipt'] and saved is not None:
                equal('workspace retry receipt versus hosted ticket', self.receipt(reply['cut']), saved[0])
        if saved is not None:
            receipt, _pin = saved
            return 'replayed', receipt.copy()
        if raw['receipt'] is not None:
            raise ValueError('workspace committed a hosted cut without a hosted ticket')
        if cut['previous'] != self.hosted or raw['previous_cid'] != self.hosted_cid:
            return 'cursor_conflict', None
        receipt = {**cut, 'generation': self.hosted['generation'] + 1}
        self.hosted_receipts[request] = receipt, f'hosted-stub/{request}'
        self.hosted = project(receipt, ('generation', 'tree'))
        self.hosted_cid = raw['tree_cid']
        return 'hosted_committed', receipt.copy()


def run_case(binary, case):
    if case['mode'] not in ('local', 'hosted') or type(case['allow_mixed']) is not bool:
        raise ValueError('invalid case mode or allow_mixed')
    with tempfile.TemporaryDirectory(prefix='workspace-vector-') as directory:
        worker = Worker(binary, directory)
        try:
            trace = Trace(worker, case)
            if not case['steps']:
                raise ValueError('expected a nonempty steps array')
            for index, step in enumerate(case['steps'], 1):
                try:
                    outcome, receipt = trace.apply(step)
                    equal('outcome', outcome, step['outcome'])
                    equal('state', trace.state(), step['state'])
                    if 'receipt' in step:
                        expected = step['receipt']
                        if expected is not None:
                            expected = {key: value for key, value in expected.items() if key != 'stamp'}
                        equal('receipt', receipt, expected)
                except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
                    raise ValueError(f'step {index} ({step.get("op")}): {error}') from error
        finally:
            worker.stop()


def main():
    parser = argparse.ArgumentParser(description='Replay schema-1 dual-cursor vectors against workspace')
    parser.add_argument('worker', type=Path)
    parser.add_argument('vectors', type=Path)
    args = parser.parse_args()
    vectors = json.loads(args.vectors.read_text(encoding='utf-8'))
    if vectors.get('schema') != 1 or not vectors.get('cases'):
        parser.error('expected schema 1 and a nonempty cases array')
    failed = steps = 0
    for case in vectors['cases']:
        try:
            run_case(args.worker.resolve(), case)
            steps += len(case['steps'])
            print(f'PASS {case["name"]} ({len(case["steps"])} steps)', flush=True)
        except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
            failed += 1
            print(f'FAIL {case.get("name")}: {error}', file=sys.stderr, flush=True)
    print(f'workspace: {len(vectors["cases"]) - failed}/{len(vectors["cases"])} cases passed; {steps} passing-case steps', flush=True)
    return bool(failed)


if __name__ == '__main__':
    sys.exit(main())
