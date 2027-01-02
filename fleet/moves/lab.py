#!/usr/bin/env python3
"""The whole moves demo on one machine: `make moves-lab [SECONDS=60]` (docs/fleet/moves.md).

The router, both proxies, both hosts, the echo server and a visitor, each in a network namespace of
its own. What runs in them is what runs in the demo: the director, the hosts' program, fcvm and the
VM, and BIRD over GRE. Only ssh and systemd are not here: the director starts the hosts' program
with nsenter, and a loop starts a proxy again.

The visitor holds a WebSocket into the VM and one to the director, and asks for what the page lets
it ask for. At the end neither of the VM's connections may have broken or lost a line."""
import base64, contextlib, json, os, pwd, re, signal, socket, struct, subprocess, sys, threading, time, uuid

BIN = os.path.abspath('target/release')
BIRD = os.environ.get('BIRD', 'bird')
IMAGE = os.environ.get('IMAGE', 'localhost/fcvm-moves:dev')
USER = int(os.environ['SUDO_UID'])
LAB = 'md' + uuid.uuid4().hex[:4]
DIR = os.path.abspath('target/moves-lab/' + LAB)
# The same filesystem as the images, and a data directory for each host.
DATA = os.environ.get('DATA', '/mnt/fcvm-btrfs/moves-lab') + '/' + LAB
# On the network that the demo's machines share.
ADDRESS = {'r': '10.231.0.1', 'p1': '10.231.0.2', 'p2': '10.231.0.3', 'a': '10.231.0.4', 'b': '10.231.0.5'}
HERE = DATA + '/data'
PROXIES, HOSTS = ('p1', 'p2'), ('a', 'b')
PUBLIC, VISITOR, ECHO = '10.231.1.1', '10.231.1.2', '10.231.2.2'
PREFIX = '100.64.0.0/16'
T = time.monotonic
# With 0, the GRE module puts devices of its own into every new network namespace on the machine.
TUNNELS = '/proc/sys/net/core/fb_tunnels_only_for_init_net'


def sh(*a, **k):
    r = subprocess.run(a, capture_output=True, text=True, **k)
    if r.returncode:
        raise SystemExit(f'FAILED {a}: {r.stderr[-2000:]}')
    return r.stdout


def ns(node):
    return f'{LAB}-{node}'


def inside(node, *cmd, user=False, env={}):
    env = ['env', *(f'{k}={v}' for k, v in env.items())]
    drop = ['setpriv', f'--reuid={USER}', f'--regid={USER}', '--init-groups', *env, 'HOME=' + pwd.getpwuid(USER).pw_dir,
            f'XDG_RUNTIME_DIR=/run/user/{USER}'] if user else env
    where = ['--target', str(procs['mounts-' + node].pid), '--mount'] if 'mounts-' + node in procs else []
    return ['nsenter', f'--net=/run/netns/{ns(node)}', *where, *drop, *cmd]


procs = {}


def start(name, cmd, **k):
    log = open(f'{DIR}/{name}.log', 'a')
    procs[name] = subprocess.Popen(cmd, stdout=k.pop('stdout', log), stderr=log, **k)
    return procs[name]


def until(what, f, limit=60):
    t = T()
    while not f():
        if T() - t > limit:
            raise SystemExit(f'FAILED: no {what} after {limit} s')
        time.sleep(.02)
    return T() - t


def link(node, name, address, via):
    sh(*inside(via[0], 'ip', 'link', 'add', 'name', via[1], 'type', 'veth', 'peer', 'name', name, 'netns', ns(node)))
    sh(*inside(via[0], 'ip', 'link', 'set', 'dev', via[1], 'up'))
    sh(*inside(node, 'ip', 'addr', 'add', address + '/24', 'dev', name))
    sh(*inside(node, 'ip', 'link', 'set', name, 'up'))


def conf(name, text):
    open(f'{DIR}/{name}', 'w').write(text)
    return f'{DIR}/{name}'


def network():
    if open(TUNNELS).read().strip() == '0':
        open(TUNNELS, 'w').write('1')
    for node in ['lan', 'c', 'e', *ADDRESS]:
        sh('ip', 'netns', 'add', ns(node))
        sh(*inside(node, 'ip', 'link', 'set', 'lo', 'up'))
        sh(*inside(node, 'sysctl', '-qw', 'net.ipv4.ip_forward=0'))
    sh(*inside('lan', 'ip', 'link', 'add', 'name', 'sw', 'type', 'bridge'))
    sh(*inside('lan', 'ip', 'link', 'set', 'sw', 'up'))
    for node, address in ADDRESS.items():
        link(node, 'eth0', address, ('lan', node))
        sh(*inside('lan', 'ip', 'link', 'set', 'dev', node, 'master', 'sw', 'mtu', '9001'))
        sh(*inside(node, 'ip', 'link', 'set', 'eth0', 'mtu', '9001'))
    link('c', 'eth0', VISITOR, ('r', 'visitors'))
    link('e', 'eth0', ECHO, ('r', 'echo'))
    sh(*inside('r', 'ip', 'addr', 'add', PUBLIC + '/24', 'dev', 'visitors'))
    sh(*inside('r', 'ip', 'addr', 'add', '10.231.2.1/24', 'dev', 'echo'))
    sh(*inside('e', 'ip', 'route', 'add', 'default', 'via', '10.231.2.1'))
    for node, role in (('r', 'router'), ('p1', 'proxy1'), ('p2', 'proxy2')):
        path = f'{DIR}/bird-{node}.conf'
        sh(*inside(node, 'fleet/moves/machine/network', role, path,
                   env={'ROUTER': ADDRESS['r'], 'PROXY1': ADDRESS['p1'], 'PROXY2': ADDRESS['p2'], 'PREFIX': PREFIX, 'ECHO': ECHO + ':7007'}))
        start('bird-' + node, inside(node, BIRD, '-f', '-c', path, '-s', f'{DIR}/{node}.ctl'))


AGAIN = '''while true; do
    "$1/current/fcvm" proxy serve --listen 0.0.0.0:7443 --proxy-tls "$2/tls/proxy" --store "$2/store" &
    echo $! > "$1/pid"
    wait
done'''


def proxy(p):
    home = f'{DIR}/{p}'
    for build in ('one', 'two'):
        os.makedirs(f'{home}/{build}')
        os.link(f'{DIR}/fcvm', f'{home}/{build}/fcvm')
    os.symlink(f'{home}/one', f'{home}/current')
    start(p, inside(p, 'bash', '-c', AGAIN, p, home, DIR))
    signal_ = lambda s: ['bash', '-c', f'kill -{s} $(cat {home}/pid)']
    path = conf(p + '.json', json.dumps({'proxy': {
        'builds': [f'{home}/one', f'{home}/two'], 'current': f'{home}/current', 'store': f'{DIR}/store',
        'restart': signal_('TERM'), 'kill': signal_('KILL')}}))
    return inside(p, BIN + '/moves-host', path)


def fcvm(host, *a, **k):
    return inside(host, BIN + '/fcvm', *a, user=True, env={'FCVM_DATA_DIR': HERE}, **k)


def machine(host):
    "A snapshot names fcvm's data directory, so both hosts have it at the same path."
    os.makedirs(f'{DATA}/{host}/work')
    sh('chown', '-R', f'{USER}:{USER}', DATA)
    script = f'mount --bind {DATA}/{host} {HERE} && mount -t tmpfs -o mode=700,uid={USER},gid={USER} moves /run/fcvm-{USER} && echo ready && exec sleep infinity'
    p = start('mounts-' + host, ['unshare', '--mount', 'sh', '-c', script], stdout=subprocess.PIPE, text=True)
    assert p.stdout.readline() == 'ready\n', open(f'{DIR}/mounts-{host}.log').read()


def base():
    "The snapshot that every VM starts from, as the demo's bundle has it."
    os.makedirs(HERE)
    for host in HOSTS:
        machine(host)
    vm = start('base', fcvm('a', 'podman', 'run', '--name', 'base', '--publish', '8443:8443', '--mem', '256', '--cpu', '1', IMAGE,
                            '--listen', '0.0.0.0:8443', '--echo', '192.0.2.7:7007', '--tls', '/tls'))
    listed = lambda: [v for v in json.loads(sh(*fcvm('a', 'ls', '--json'))) if v['name'] == 'base' and v['health_status'] == 'healthy']
    until('base VM', lambda: vm.poll() is not None or listed(), 120)
    assert vm.poll() is None, 'the base VM ended'
    sh(*fcvm('a', 'snapshot', 'create', 'base', '--tag', 'base'))
    vm.terminate(); vm.wait(60)
    sh(*fcvm('a', 'snapshot', 'export', 'base', '--output', HERE + '/base.tar'))
    os.rename(f'{DATA}/a/base.tar', f'{DATA}/b/base.tar')
    sh(*fcvm('b', 'snapshot', 'import', '--input', HERE + '/base.tar'))
    os.unlink(f'{DATA}/b/base.tar')


def hosts():
    told = {}
    for host, other in (('a', 'b'), ('b', 'a')):
        data = f'{DATA}/{host}'
        start('hold-' + host, fcvm(host, 'snapshot', 'hold', 'base'), stdout=open(data + '/work/held', 'w'))
        until('held base', lambda: os.path.getsize(data + '/work/held'))
        path = conf(host + '.json', json.dumps({'host': {
            'fcvm': BIN + '/fcvm', 'data': HERE, 'base': 'base', 'held': HERE + '/work/held', 'work': HERE + '/work',
            'proxy': ['--proxy', ADDRESS['p1'] + ':7443', '--proxy', ADDRESS['p2'] + ':7443', '--proxy-tls', f'{DIR}/tls/{host}'],
            'peer': ['sudo', '-n', *inside(other, BIN + '/moves-host', f'{DIR}/{other}.json', user=True)]}}))
        told[host] = inside(host, BIN + '/moves-host', path, user=True)
    return told


started = []


def director(told):
    path = conf('director.json', json.dumps({
        'listen': PUBLIC + ':8443', 'vm_tls': DIR + '/vm-tls', 'hosts': [told[h] for h in HOSTS], 'proxies': [told[p] for p in PROXIES],
        'devices': ['gre-' + p for p in PROXIES], 'public': PUBLIC + ':443', 'echo': ECHO + ':7007'}))
    start('director', inside('r', BIN + '/moves-director', path))
    started.append(path)


class Socket:
    "A WebSocket of the visitor."
    def __init__(self, port, tls=False):
        # Its namespace is the thread's that makes it.
        fd = os.open(f'/run/netns/{ns("c")}', os.O_RDONLY)
        os.setns(fd, os.CLONE_NEWNET); os.close(fd)
        self.s = socket.create_connection((PUBLIC, port), 10)
        if tls:
            import ssl
            context = ssl.create_default_context(cafile=DIR + '/vm-tls/cert.pem')
            self.s = context.wrap_socket(self.s, server_hostname='vm.moves.example')
        key = base64.b64encode(os.urandom(16)).decode()
        self.s.sendall(f'GET / HTTP/1.1\r\nHost: lab\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n'.encode())
        self.r = self.s.makefile('rb')
        assert b'101' in self.r.readline()
        while self.r.readline() != b'\r\n':
            pass
        self.s.settimeout(None)
        self.lock = threading.Lock()

    def say(self, text):
        data, mask = text.encode(), os.urandom(4)
        with self.lock:
            self.s.sendall(bytes([0x81, 0x80 | len(data)]) + mask + bytes(c ^ mask[i % 4] for i, c in enumerate(data)))

    def hear(self):
        kind, n = self.r.read(2)
        if n > 125:
            n = struct.unpack('>H', self.r.read(2))[0]
        data = self.r.read(n)
        return data.decode() if kind == 0x81 else None


class Visitor:
    def __init__(self):
        self.state, self.refused, self.errors = {}, [], []
        self.sent = self.back = self.out_lines = 0
        self.conn = self.out = None
        self.gap = self.longest = 0
        self.last, self.over, self.quiet = T(), False, False
        threading.Thread(target=self.guard, args=(self.watch,), daemon=True).start()

    def guard(self, f):
        try:
            f()
        except Exception as e:
            if not self.over:
                self.errors.append(f'{f.__name__}: {e!r}')

    def watch(self):
        self.director = Socket(8443)
        while text := self.director.hear():
            said = json.loads(text)
            if 'no' in said:
                self.refused.append(said['no'])
            else:
                self.state = said
        raise EOFError('the director hung up')

    def hold(self):
        "The connection into the VM: ten numbers a second, each of which comes back."
        vm = Socket(443, tls=True)
        self.last = T()
        def speak():
            while not self.quiet:
                vm.say(str(self.sent)); self.sent += 1
                time.sleep(.1)
        self.speaker = threading.Thread(target=self.guard, args=(speak,), daemon=True)
        self.speaker.start()
        while text := vm.hear():
            now = T()
            self.gap = max(self.gap, now - self.last); self.longest = max(self.longest, self.gap); self.last = now
            if text[0] != '{':
                assert int(text) == self.back, f'{text} came for {self.back}'
                self.back += 1
                continue
            said = json.loads(text)
            out = said['out']
            # The base has no connection out. The first comes soon after the VM's start.
            self.out = self.out or out['conn']
            assert said['conn'] == (self.conn or said['conn']) and out['conn'] == self.out and not out['lost'], said
            self.conn, self.out_lines = said['conn'], out['lines']
        raise EOFError('the VM hung up')

    def steps(self, seconds, asks):
        "Report every step, and ask for some."
        end, seen, step = T() + seconds, self.state.get('last'), None
        while T() < end or self.state.get('step') or asks:
            assert T() < end + 60, f'never done: {asks}, {self.refused[-3:]}'
            assert not self.errors, self.errors
            state = self.state
            if state.get('step') and not step:
                step, self.gap = state['step'], 0
            if state.get('last') != seen and state.get('last'):
                seen, step = state['last'], None
                back = self.back
                until('line after the step', lambda: self.errors or self.back > back + 5)
                print(json.dumps({**{k: v for k, v in seen.items() if k != 'since'}, 'silence': round(self.gap, 2),
                                  'carries': [p['state'] for p in state['proxies']]}), flush=True)
                assert seen['ok'], 'a step failed'
            if asks and not state.get('step') and not state.get('refused', {}).get(asks[0]):
                refused = len(self.refused)
                self.director.say(json.dumps({'do': asks[0]}))
                until('answer', lambda: self.state.get('step') or len(self.refused) > refused or self.errors, 30)
                if self.state.get('step'):
                    asks.pop(0)
            time.sleep(.05)


def main(seconds):
    os.makedirs(DIR + '/vm-tls')
    os.chown(DIR, USER, USER)
    sh('cp', '--reflink=auto', BIN + '/fcvm', DIR + '/fcvm')
    sh('openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes', '-days', '2', '-subj', '/CN=vm.moves.example',
       '-addext', 'subjectAltName=DNS:vm.moves.example', '-keyout', DIR + '/vm-tls/key.pem', '-out', DIR + '/vm-tls/cert.pem')
    sh(BIN + '/fcvm', 'proxy', 'certs', DIR + '/tls', '--host', 'a', '--host', 'b')
    sh('chown', '-R', f'{USER}:{USER}', DIR)
    network()
    start('echo', inside('e', BIN + '/moves-echo', '--listen', ECHO + ':7007'))
    told = {p: proxy(p) for p in PROXIES}
    base()
    told.update(hosts())
    director(told)
    until('director', lambda: 'listening' in open(f'{DIR}/director.log').read())
    time.sleep(.2)
    t = T()
    if idle := float(os.environ.get('IDLE', 0)):
        # Nobody watches, and nothing moves.
        time.sleep(idle)
        t = T()
    visitor = held()
    print(f'the VM runs and is connected after {T() - t:.1f} s', flush=True)
    if page := os.environ.get('PAGE'):
        # A program that looks at it from where the visitor is.
        start('page', inside('c', *page.split(), f'ws://{PUBLIC}:8443/events', f'wss://{PUBLIC}/', user=True))
    visitor.steps(seconds, ['move', 'upgrade', 'kill', 'move'])
    finish(visitor)
    if page:
        assert procs['page'].wait(60) == 0, 'the page failed'
        return
    faults(told)


def finish(visitor):
    assert not visitor.errors, visitor.errors
    visitor.quiet = True
    visitor.speaker.join()
    until('last line', lambda: visitor.errors or visitor.back == visitor.sent)
    assert not visitor.errors, visitor.errors
    visitor.over = True
    print(f'in: {visitor.back} lines, none lost, longest silence {visitor.longest:.2f} s; '
          f'out: {visitor.out_lines} lines, none lost; '
          f'{len(visitor.refused)} commands refused')


def running(visitor, limit=60):
    return until('VM', lambda: visitor.errors or visitor.state.get('vm', {}).get('state') == 'running', limit)


def held():
    "A new visitor, connected to the director and into the VM."
    visitor = Visitor()
    running(visitor)
    threading.Thread(target=visitor.guard, args=(visitor.hold,), daemon=True).start()
    until('report of the VM', lambda: visitor.errors or visitor.out, 30)
    assert not visitor.errors, visitor.errors
    return visitor


def vms():
    "The VM of each host that has one."
    return {h: v['pid'] for h in HOSTS for v in json.loads(sh(*fcvm(h, 'ls', '--json'))) if v['name'] == 'moves' and v['status'] != 'stopped'}


def faults(told):
    "What the table in docs/fleet/moves.md has, as far as one machine can."
    documents = lambda: {f for f in os.listdir(DIR + '/store') if f.endswith('.json')}

    # The director dies at some moment of a move, and another one takes over. The VM's connections
    # live on, and there is one VM.
    for wait in (0, .05, .1, .15, .2, .3):
        before = held()
        until('moment for a move', lambda: before.state.get('next') and not before.state.get('step') and not before.state['refused'])
        before.director.say('{"do": "move"}')
        until('move', lambda: before.state.get('step'), 10)
        time.sleep(wait)
        procs['director'].kill(); procs['director'].wait()
        sent = before.back
        director(told)
        until('director', lambda: open(f'{DIR}/director.log').read().count('listening') == len(started))
        time.sleep(.1)
        after = Visitor(); took = running(after)
        until('line', lambda: before.back > sent + 5, 30)
        # It lost the director, and nothing else.
        assert all(e.startswith('watch') for e in before.errors), before.errors
        assert len(vms()) == 1, vms()
        after.over = before.over = True
        print(f'the director died {wait} s into a move: the VM ran for the next one after {took:.2f} s, '
              f'longest silence {before.longest:.2f} s, no line lost', flush=True)

    # The VM dies. Another is started, and what the proxies kept of the first goes.
    visitor, old = held(), documents()
    (host, pid), = vms().items()
    os.kill(pid, signal.SIGKILL)
    t = T()
    until('new VM', lambda: documents() and not documents() & old, 60)
    visitor.over = True
    after = held()
    assert len(vms()) == 1, vms()
    print(f'the VM was killed: a new one served a visitor after {T() - t:.1f} s', flush=True)

    # The other host has no base any more: no move, and the VM stays.
    (host, pid), = vms().items()
    other = HOSTS[1 - HOSTS.index(host)]
    hold = procs['hold-' + other]
    hold.terminate(); hold.wait(30)
    until('refusal', lambda: after.state['refused'].get('move') and not after.state.get('step'), 30)
    print('a host without its base:', after.state['refused'], flush=True)
    start('hold-' + other, fcvm(other, 'snapshot', 'hold', 'base'), stdout=open(f'{DATA}/{other}/work/held', 'w'))
    after.errors or after.steps(8, ['move'])
    finish(after)


def done():
    for host in HOSTS if 'mounts-b' in procs else ():
        r = subprocess.run(fcvm(host, 'ls', '--json'), capture_output=True, text=True)
        for vm in json.loads(r.stdout or '[]') if r.returncode == 0 else []:
            if vm['name'] == 'moves' and vm['status'] != 'stopped':
                with contextlib.suppress(ProcessLookupError):
                    os.kill(vm['pid'], signal.SIGTERM)
    for name, p in reversed(list(procs.items())):
        if p.poll() is None:
            p.terminate()
            if name in PROXIES:
                subprocess.run(['bash', '-c', f'kill $(cat {DIR}/{name}/pid)'])
            try:
                p.wait(30)
            except subprocess.TimeoutExpired:
                print('had to kill', name); p.kill(); p.wait()
    for node in ['lan', 'c', 'e', *ADDRESS]:
        subprocess.run(['ip', 'netns', 'del', ns(node)])


ok = False
signal.signal(signal.SIGTERM, lambda *_: sys.exit('stopped'))
try:
    main(float(sys.argv[1]) if len(sys.argv) > 1 else 60)
    ok = True
finally:
    done()
    print('OK' if ok else 'NOT OK', 'logs', DIR, 'data', DATA)
