#!/usr/bin/env python3
"""`fcvm proxy` on a whole network, on one machine: `make proxy-lab [SCENARIOS="moves faults"]`.

Two VM hosts, two proxies and a client, each in a network namespace of its own, behind a router
that learns by BGP which proxy has the way to the VM. What runs in them is real: fcvm and its VMs,
BIRD with BFD, and in front of the client a firewall that knows every connection from its first
packet on. No namespace has a way out, so a run disturbs nothing on the machine.

Each scenario prints for every event the longest silence on a connection the guest opened and on
one the client opened. At the end no connection may have broken, lost a byte or changed one."""
import ctypes, hashlib, json, os, pwd, re, resource, selectors, signal, socket, subprocess, sys, threading, time, uuid

FCVM = os.path.abspath(os.environ.get('FCVM', 'target/release/fcvm'))
BIRD = os.environ.get('BIRD', 'bird')
IMAGE = os.environ['IMAGE']
USER = int(os.environ['SUDO_UID'])
LAB = 'pl' + uuid.uuid4().hex[:4]
DIR = os.path.abspath('target/proxy-lab/' + LAB)
NODES = {'p1': 1, 'p2': 2, 'c': 3, 'h1': 4, 'h2': 5}
PROXIES = ('p1', 'p2')
CLIENT, PREFIX = '10.231.3.2', '100.64.0.0/16'
T = time.monotonic
libc = ctypes.CDLL(None, use_errno=True)


def sh(*a, **k):
    r = subprocess.run(a, capture_output=True, text=True, **k)
    if r.returncode:
        raise SystemExit(f'FAILED {a}: {r.stderr}')
    return r.stdout


def ns(node):
    return f'{LAB}-{node}'


def inside(node, *cmd, user=False):
    drop = ['setpriv', f'--reuid={USER}', f'--regid={USER}', '--init-groups', 'env', 'HOME=' + pwd.getpwuid(USER).pw_dir,
            f'XDG_RUNTIME_DIR=/run/user/{USER}'] if user else []
    return ['nsenter', f'--net=/run/netns/{ns(node)}', *drop, *cmd]


def enter(node):
    "Move this thread into a node's network: sockets it makes are there."
    fd = os.open(f'/run/netns/{ns(node)}', os.O_RDONLY)
    assert libc.setns(fd, 0x40000000) == 0, os.strerror(ctypes.get_errno())
    os.close(fd)


def on_client(f):
    out = []
    def run():
        enter('c')
        out.append(f())
    t = threading.Thread(target=run)
    t.start(); t.join()
    return out[0]


procs = {}


def start(name, cmd, **k):
    log = open(f'{DIR}/{name}.log', 'a')
    procs[name] = subprocess.Popen(cmd, stdout=k.pop('stdout', log), stderr=log, **k)
    return procs[name]


def build():
    os.makedirs(DIR)
    os.chown(DIR, USER, USER)
    for node in ['r', *NODES]:
        sh('ip', 'netns', 'add', ns(node))
        sh(*inside(node, 'ip', 'link', 'set', 'lo', 'up'))
        sh(*inside(node, 'sysctl', '-qw', 'net.ipv4.ip_forward=' + ('1' if node[0] in 'rp' else '0'),
                   # Strict where a proxy is: what comes from a VM must fit the routes to the VMs.
                   'net.ipv4.conf.all.rp_filter=' + ('1' if node in PROXIES else '0')))
    for node, n in NODES.items():
        sh(*inside('r', 'ip', 'link', 'add', node, 'type', 'veth', 'peer', 'name', 'eth0', 'netns', ns(node)))
        sh(*inside('r', 'ip', 'addr', 'add', f'10.231.{n}.1/24', 'dev', node))
        sh(*inside('r', 'ip', 'link', 'set', node, 'up'))
        sh(*inside(node, 'ip', 'addr', 'add', f'10.231.{n}.2/24', 'dev', 'eth0'))
        sh(*inside(node, 'ip', 'link', 'set', 'eth0', 'up'))
        sh(*inside(node, 'ip', 'route', 'add', 'default', 'via', f'10.231.{n}.1'))
    # A firewall in front of the client that knows every connection, from its first packet on.
    rules = """table ip wall {
  chain known {
    ct state established,related accept
    tcp flags & (syn | ack) == syn accept
    meta l4proto != tcp accept
    counter drop
  }
  chain forward {
    type filter hook forward priority 0;
    oifname "c" jump known
    iifname "c" jump known
  }
}"""
    sh(*inside('r', 'nft', '-f', '-'), input=rules)
    sh(*inside('r', 'sysctl', '-qw', 'net.netfilter.nf_conntrack_tcp_loose=0'))
    for p in PROXIES:
        n = NODES[p]
        conf(p, f'''router id 10.231.{n}.2;
ipv4 table vms;
protocol device {{}}
protocol bfd {{ interface "eth0" {{ interval 100 ms; multiplier 3; }}; }}
protocol kernel {{ kernel table 118; learn; scan time 5; ipv4 {{ table vms; import where source = RTS_INHERIT && net.len = 32; export none; }}; }}
protocol bgp {{ local 10.231.{n}.2 as 65001; neighbor 10.231.{n}.1 as 65000; bfd on; hold time 9;
  ipv4 {{ table vms; import none; export filter {{ bgp_med = krt_metric; accept; }}; next hop self; }}; }}
''')
    conf('r', '''router id 10.231.0.1;
protocol device {}
protocol bfd { interface "*" { interval 100 ms; multiplier 3; }; }
protocol kernel { ipv4 { export all; }; }
''' + ''.join(f'''protocol bgp {p} {{ local 10.231.{NODES[p]}.1 as 65000; neighbor 10.231.{NODES[p]}.2 as 65001; bfd on; hold time 9;
  ipv4 {{ import where net ~ [ {PREFIX}+ ]; export none; }}; }}
''' for p in PROXIES))
    sh(FCVM, 'proxy', 'certs', DIR + '/tls', '--host', 'h1', '--host', 'h2')
    sh('chown', '-R', f'{USER}:{USER}', DIR)


def conf(node, text):
    open(f'{DIR}/bird-{node}.conf', 'w').write(f'log "{DIR}/bird-{node}.log" all;\n' + text)
    start('bird-' + node, inside(node, BIRD, '-f', '-c', f'{DIR}/bird-{node}.conf', '-s', f'{DIR}/{node}.ctl'))


def proxy(p):
    q = start(p, inside(p, FCVM, 'proxy', 'serve', '--listen', '0.0.0.0:7443', '--proxy-tls', DIR + '/tls/proxy',
                        '--store', DIR + '/store', '--resolver', CLIENT), stdout=subprocess.PIPE, text=True)
    assert 'listening' in q.stdout.readline(), open(f'{DIR}/{p}.log').read()
    threading.Thread(target=lambda: [None for _ in q.stdout], daemon=True).start()


streams, held, answers, stop = {}, [], [], threading.Event()


def lines(s, k):
    d = streams[k] = dict(sent=0, got=0, bad=0, gap=0.0, last=T(), err=None)
    def write():
        try:
            while not stop.is_set():
                s.sendall(b'%d %s\n' % (d['sent'], b'x' * 100)); d['sent'] += 1; time.sleep(.01)
            s.shutdown(1); d['done'] = True
        except OSError as e:
            d['err'] = repr(e)
    threading.Thread(target=write, daemon=True).start()
    try:
        for l in s.makefile('rb'):
            if l != b'%d %s\n' % (d['got'], b'x' * 100):
                d['bad'] += 1
            t = T(); d['gap'] = max(d['gap'], t - d['last']); d['last'] = t; d['got'] += 1
    except OSError as e:
        d['err'] = repr(e)


def bulk(s):
    h, n, b = hashlib.sha256(), 0, os.urandom(1 << 20)
    d = streams['bulk'] = dict(MiB=0)
    try:
        while not stop.is_set():
            c = n.to_bytes(8, 'big') + b; s.sendall(c); h.update(c); n += 1; d['MiB'] = n; time.sleep(.01)
        s.shutdown(1); d['sha'] = h.hexdigest()
    except OSError as e:
        d['err'] = repr(e)


def serve(f):
    l = on_client(lambda: socket.create_server(('0.0.0.0', 0)))
    def accept():
        while True:
            s, _ = l.accept(); threading.Thread(target=f, args=(s,), daemon=True).start()
    threading.Thread(target=accept, daemon=True).start()
    return l.getsockname()[1]


def names():
    "A name server that says 10.231.3.2 to everything."
    u = on_client(lambda: (lambda s: (s.bind(('0.0.0.0', 53)), s)[1])(socket.socket(socket.AF_INET, socket.SOCK_DGRAM)))
    def run():
        while True:
            q, who = u.recvfrom(4096)
            end = q.index(b'\0', 12) + 5
            a = b'\xc0\x0c\0\1\0\1\0\0\0\5\0\4' + socket.inet_aton(CLIENT) if q[end - 4:end - 2] == b'\0\1' else b''
            u.sendto(q[:2] + b'\x81\x80\0\1' + (b'\0\1' if a else b'\0\0') + b'\0\0\0\0' + q[12:end] + a, who)
    threading.Thread(target=run, daemon=True).start()


def through(host):
    return ['--proxy', '10.231.1.2:7443', '--proxy', '10.231.2.2:7443', '--proxy-tls', f'{DIR}/tls/{host}']


def until(what, f, limit=60):
    t = T()
    while not f():
        if T() - t > limit:
            raise SystemExit(f'FAILED {what}: {streams}')
        time.sleep(.01)
    return T() - t


hop, vm, here = 0, None, 'h1'


def boot():
    global vm
    ports = [serve(lambda s: lines(s, 'out')), serve(bulk), serve(held.append), serve(lambda s: answers.append(s.makefile().readline().split()[:1]))]
    names()
    o, b, i, r = ports
    script = f'nc peer.lab {o} -e cat & nc peer.lab {i} -e cat & nc peer.lab {b} | sha256sum | nc peer.lab {r} & exec /echo'
    vm = start('vm-0', inside('h1', FCVM, 'podman', 'run', '--name', f'{LAB}-0', '--publish', '8080:8080', '--mem', '512', '--cpu', '2',
                              *through('h1'), IMAGE, 'sh', '-c', script, user=True))
    until('the first streams', lambda: streams.get('out', {}).get('got', 0) > 20 and held and 'bulk' in streams, 120)
    document = [f for f in os.listdir(DIR + '/store') if f.endswith('.json')]
    global address
    address = document[0][:-5]
    s = on_client(lambda: socket.create_connection((address, 8080), 10))
    s.settimeout(None)
    threading.Thread(target=lines, args=(s, 'in'), daemon=True).start()
    until('the published port', lambda: streams.get('in', {}).get('got', 0) > 20)
    print('VM', address, 'metrics', metrics(), flush=True)


def metrics():
    out = {}
    for p in PROXIES:
        r = subprocess.run(inside(p, 'ip', 'route', 'show', 'table', '118'), capture_output=True, text=True).stdout
        m = re.search(rf'^{re.escape(address)} .*metric (\d+)', r, re.M)
        out[p] = 2**32 - 2 - int(m[1]) if m else None
    out['router'] = (re.search(r'dev (\S+)', sh(*inside('r', 'ip', 'route', 'get', address))) or [0, None])[1]
    return out


def event(what, f):
    for k in ('out', 'in'):
        streams[k]['gap'] = 0
    t = T(); f()
    g = {k: streams[k]['got'] for k in ('out', 'in')}
    until('the streams after ' + what, lambda: all(streams[k]['got'] > g[k] + 100 for k in g))
    print(json.dumps(dict(event=what, took=round(T() - t, 2), longest_silence={k: round(streams[k]['gap'], 2) for k in g}, way=metrics(),
                          errors=[e for e in (streams[k].get('err') for k in ('out', 'in', 'bulk')) if e])), flush=True)


def move():
    global hop, vm, here
    hop += 1; here = 'h2' if here == 'h1' else 'h1'
    tag = f'{LAB}-{hop}'
    old = vm
    with open(f'{DIR}/create-{hop}.log', 'w') as log:
        c = subprocess.run(inside('h1' if here == 'h2' else 'h2', FCVM, 'snapshot', 'create', '--pid', str(vm.pid), '--tag', tag, '--move', user=True), stdout=log, stderr=log)
    if c.returncode:
        raise SystemExit('FAILED create: ' + open(f'{DIR}/create-{hop}.log').read()[-1500:])
    vm = start(f'vm-{hop}', inside(here, FCVM, 'snapshot', 'run', '--snapshot', tag, '--name', tag, *through(here), user=True))
    old.wait(60)


def end(p, sig):
    procs[p].send_signal(sig); procs[p].wait(20)


def restart(p, sig=signal.SIGTERM, away=0.0):
    end(p, sig); time.sleep(away); proxy(p)


def link(node, up):
    sh(*inside('r', 'ip', 'link', 'set', node, 'up' if up else 'down'))


def using():
    return metrics()['router']


def other(p):
    return PROXIES[1 - PROXIES.index(p)]


def many(n):
    "Connections that all say something twenty times a second."
    resource.setrlimit(resource.RLIMIT_NOFILE, (2 * n + 1000,) * 2)
    socks = on_client(lambda: [socket.create_connection((address, 8080), 10) for _ in range(n)])
    sent, back, broken = [0] * n, [0] * n, set()
    last, silence, quiet, over = [T()] * n, [0.0] * n, threading.Event(), threading.Event()
    selector = selectors.DefaultSelector()
    for i, s in enumerate(socks):
        s.setblocking(False)
        selector.register(s, selectors.EVENT_READ, i)

    def read():
        while not over.is_set():
            for key, _ in selector.select(.1):
                i = key.data
                try:
                    data = key.fileobj.recv(4096)
                except OSError:
                    data = b''
                # Each connection says the alphabet, over and over.
                if not data or any(c != 97 + (back[i] + k) % 26 for k, c in enumerate(data)):
                    broken.add(i)
                    selector.unregister(key.fileobj)
                    continue
                back[i] += len(data)
                silence[i] = max(silence[i], T() - last[i])
                last[i] = T()

    def write():
        while not quiet.is_set():
            for i, s in enumerate(socks):
                try:
                    s.send(bytes([97 + sent[i] % 26]))
                    sent[i] += 1
                except OSError:
                    pass
            time.sleep(.05)

    threads = [threading.Thread(target=f, daemon=True) for f in (read, write)]
    for t in threads:
        t.start()
    time.sleep(1)
    event(f'a move with {n} connections', move)
    event(f'the proxy in use restarts with {n} connections', lambda: restart(using()))
    event(f'the proxy in use is killed with {n} connections', lambda: restart(using(), signal.SIGKILL, 1))
    quiet.set()
    threads[1].join()
    until('every byte of every connection', lambda: broken or back == sent)
    over.set()
    threads[0].join()
    silence.sort()
    print(f'{n} connections: {len(broken)} broken, {sum(back)} bytes back in order; longest silence '
          f'of each: median {silence[n // 2]:.2f} s, 99 % {silence[n * 99 // 100]:.2f} s, '
          f'worst {silence[-1]:.2f} s')
    assert not broken


def moves():
    for n in range(1, 5):
        event(f'move {n}', move)


def proxies():
    event('the proxy in use is upgraded', lambda: restart(using()))
    event('the other proxy is upgraded', lambda: restart(other(using())))
    event('the proxy in use is killed, and starts 3 s later', lambda: restart(using(), signal.SIGKILL, 3))

    def both():
        for p in PROXIES:
            end(p, signal.SIGKILL)
        for p in PROXIES:
            proxy(p)
    event('both are killed, and start at once', both)

    def move_without():
        for p in PROXIES:
            end(p, signal.SIGTERM)
        later = threading.Timer(1, lambda: [proxy(p) for p in PROXIES])
        later.start()
        move()
        later.join()
    event('a move while there is no proxy for 1 s', move_without)


def faults():
    def hang():
        p = procs[using()]
        p.send_signal(signal.SIGSTOP)
        time.sleep(8)
        p.send_signal(signal.SIGCONT)
    event('the proxy in use hangs for 8 s', hang)

    def cut(node, seconds):
        link(node, False)
        time.sleep(seconds)
        link(node, True)
    event('the link of the proxy in use is down for 8 s', lambda: cut(using(), 8))
    event("the VM's host has no network for 5 s", lambda: cut(here, 5))

    def move_past():
        p = using()
        end(p, signal.SIGKILL)
        move()
        proxy(p)
    event('a move while the proxy in use is dead', move_past)


def routing():
    def silence_bgp():
        end('bird-' + using(), signal.SIGKILL)
        time.sleep(3)
    event('BGP of the proxy in use dies, and its tunnel does not', silence_bgp)
    event('a move in that', move)


def loss():
    for n in NODES:
        sh(*inside('r', *'tc qdisc add dev'.split(), n, *'root netem delay 10ms 5ms loss 1% duplicate 1%'.split()))
    event('1 % lost, 1 % twice, 10 ms late and out of order', lambda: time.sleep(5))
    event('a move in that', move)
    event('the proxy in use restarts in that', lambda: restart(using()))
    for n in NODES:
        sh(*inside('r', *'tc qdisc del dev'.split(), n, 'root'))


def speed(MiB=1024):
    "To the guest and back, over one connection."
    s = on_client(lambda: socket.create_connection((address, 8080), 10))
    s.settimeout(60)
    data, started = os.urandom(1 << 20), T()
    threading.Thread(target=lambda: [s.sendall(data) for _ in range(MiB)], daemon=True).start()
    answer = s.makefile('rb')
    for _ in range(MiB):
        back = answer.read(len(data))
        assert back == data, f'{len(back)} bytes came back, or others'
    print(f'one connection: {(MiB << 23) / (T() - started) / 1e9:.1f} Gbit/s each way at once')


SCENARIOS = dict(moves=moves, proxies=proxies, faults=faults, routing=routing, loss=loss,
                 many=lambda: many(5000), speed=speed)


def done():
    for name, p in reversed(list(procs.items())):
        if p.poll() is None:
            p.send_signal(signal.SIGCONT); p.send_signal(signal.SIGTERM)
            try:
                p.wait(30)
            except subprocess.TimeoutExpired:
                print('had to kill', name); p.kill(); p.wait()
    for node in ['r', *NODES]:
        subprocess.run(['ip', 'netns', 'del', ns(node)])


ok = False
signal.signal(signal.SIGTERM, lambda *_: sys.exit('stopped'))
try:
    build(); proxy('p1'); proxy('p2'); boot()
    for s in sys.argv[1:]:
        SCENARIOS[s]()
    s = held[0]; s.settimeout(30); t = T(); s.sendall(b'hello\n')
    assert s.recv(99) == b'hello\n'
    print('the connection that was idle all the time answers in', round((T() - t) * 1000, 1), 'ms')
    stop.set()
    until('the ends', lambda: answers and all(streams[k].get('done') and streams[k]['got'] == streams[k]['sent'] for k in ('out', 'in')), 60)
    for k in ('out', 'in'):
        print(k, {a: x for a, x in streams[k].items() if a not in ('last', 'gap')})
    assert not any(streams[k]['bad'] or streams[k]['err'] for k in ('out', 'in'))
    assert [streams['bulk'].get('sha')] == answers[0], (streams['bulk'], answers)
    print('bulk', streams['bulk']['MiB'], 'MiB, the same hash on both sides')
    print('dropped by the firewall:', re.search(r'packets (\d+)', sh(*inside('r', 'nft', 'list', 'ruleset')))[1])
    ok = True
finally:
    done()
    print('OK' if ok else 'NOT OK', 'logs', DIR)
