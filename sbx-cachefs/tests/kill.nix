{ testers, sbx-cachefs }:
testers.runNixOSTest {
  name = "sbx-cachefs-kill";
  nodes.machine =
    { pkgs, ... }:
    {
      programs.fuse.enable = true;
      users.users.alice.isNormalUser = true;
      environment.systemPackages = [
        pkgs.lvm2.bin
        pkgs.python3
      ];
      virtualisation = {
        cores = 4;
        memorySize = 2048;
        emptyDiskImages = [ 2048 ];
      };
    };
  testScript = ''
    import random

    BIN = "${sbx-cachefs}/bin/sbx-cachefs"
    STATE = "/data/state"
    M = "/home/alice/m"

    HOLD = """
    import mmap, os, sys
    f = os.open(sys.argv[1], os.O_RDWR)
    m = mmap.mmap(f, 4096)
    m[0]
    open("/tmp/ready", "w").close()
    while not os.path.exists("/tmp/go"):
        pass
    m[0:4] = b"MORE"
    os.pread(f, 1 << 20, 20 << 20)
    """

    LOAD = """
    import mmap, os, random, sys
    root, seed = sys.argv[1], int(sys.argv[2])
    r = random.Random(seed)
    while True:
        path = f"{root}/{r.randrange(12)}"
        f = os.open(path, os.O_RDWR | os.O_CREAT)
        size = r.choice([3000, 200000, 4000000])
        if r.random() < 0.5:
            os.pwrite(f, r.randbytes(size), 0)
        os.ftruncate(f, max(size, os.fstat(f).st_size))
        m = mmap.mmap(f, size)
        for _ in range(20):
            at = r.randrange(size)
            m[at] = (m[at] + 1) % 256
        os.pread(f, size, 0)
        os.close(f)
    """


    def unit(name, command):
        machine.succeed(
            f"systemctl reset-failed {name} 2>/dev/null || true; "
            f"systemd-run --unit={name} --uid=alice -p KillMode=process "
            f"-E PATH=/run/wrappers/bin:/run/current-system/sw/bin {command}"
        )


    def pid():
        return machine.succeed("systemctl show -P MainPID cachefs").strip()


    def start():
        unit("cachefs", f"{BIN} --state {STATE} daemon --idle 100000")
        machine.wait_until_succeeds(f"{call('usage')}", timeout=20)


    def call(args):
        return f"su alice -c '{BIN} --state {STATE} {args}'"


    def gone(process):
        machine.wait_until_fails(f"test -e /proc/{process}", timeout=20)


    machine.wait_for_unit("multi-user.target")
    machine.succeed(
        "modprobe fuse",
        "echo 0 $(blockdev --getsz /dev/vdb) linear /dev/vdb 0 | dmsetup create data",
        "mkfs.ext4 -q /dev/mapper/data",
        "mkdir /data && mount /dev/mapper/data /data",
        "install -d -o alice /data/state",
        "su alice -c 'mkdir /home/alice/m'",
    )
    for name, code in [("hold", HOLD), ("load", LOAD)]:
        machine.succeed(f"cat > /tmp/{name}.py <<'PY'\n{code.strip()}\nPY")

    with subtest("a daemon killed while a flush and a read wait lets go of the mount"):
        start()
        machine.succeed(call(f"mount w {M}"))
        machine.succeed(f"su alice -c 'head -c 40M /dev/urandom > {M}/big; cp {M}/big /tmp/big'")
        machine.succeed(call("flush w"))
        machine.succeed("systemctl stop cachefs")
        start()
        unit("hold", f"python3 /tmp/hold.py {M}/big")
        machine.wait_for_file("/tmp/ready", timeout=20)
        machine.succeed("sync; sleep 1; sync; echo 3 > /proc/sys/vm/drop_caches")
        machine.succeed("dmsetup suspend --noflush --nolockfs data")
        machine.succeed("touch /tmp/go")
        machine.sleep(2)
        unit("flush", f"{BIN} --state {STATE} flush w")
        machine.sleep(3)
        helper = machine.succeed("pgrep -fx '/proc/self/exe write-back'").split()
        for process in helper:
            machine.succeed(f"grep -q folio_wait /proc/{process}/wchan || grep -q request_wait /proc/{process}/wchan")
            machine.succeed(f"ls -l /proc/{process}/fd | grep pipe")
            machine.fail(f"ls -l /proc/{process}/fd | grep /dev/fuse")
        daemon = pid()
        holder = machine.succeed("systemctl show -P MainPID hold").strip()
        assert holder != "0", "the read did not wait"
        machine.succeed(f"kill -9 {daemon}")
        machine.succeed("dmsetup resume data")
        for process in [daemon, holder, *helper]:
            gone(process)
        start()
        machine.succeed(f"head -c 4 {M}/big > /dev/null || su alice -c 'cat {M}/big' > /tmp/now")
        machine.succeed(f"su alice -c 'cmp -i 4096 {M}/big /tmp/big'")

    with subtest("kills during flushes under load"):
        for i in range(60):
            for n in range(6):
                unit(f"load{n}", f"python3 /tmp/load.py {M} {i * 10 + n}")
            unit("flush", f"sh -c 'while {BIN} --state {STATE} flush w; do :; done'")
            machine.succeed(f"sleep {0.2 + random.random()}")
            daemon = pid()
            loads = [
                machine.succeed(f"systemctl show -P MainPID load{n}").strip() for n in range(6)
            ]
            machine.succeed(f"kill -9 {daemon}")
            for process in [daemon, *(p for p in loads if p != "0")]:
                gone(process)
            machine.succeed("systemctl stop flush 'load*' || true")
            start()
            machine.succeed(f"su alice -c 'cat {M}/* > /dev/null'")

    with subtest("nothing is left behind"):
        machine.succeed("systemctl stop cachefs")
        machine.wait_until_fails("ls /sys/fs/fuse/connections | grep .", timeout=20)
        machine.fail("ps -eo stat,comm | grep -E '^[DZ].*(cachefs|python)'")
  '';
}
