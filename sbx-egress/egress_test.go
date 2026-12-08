package main

import (
	"fmt"
	"net"
	"net/netip"
	"os"
	"slices"
	"strings"
	"testing"
	"time"
)

func hasResult(event map[string]any) bool { return event["result"] != nil }

func noLinks(t *testing.T, s *sandbox, want ...string) {
	t.Helper()
	var links []string
	for _, link := range s.ok("links")["links"].([]any) {
		links = append(links, link.(string))
	}
	if !slices.Equal(links, want) {
		t.Fatalf("links %v, want %v", links, want)
	}
}

func fakeAddr(t *testing.T, result map[string]any) string {
	t.Helper()
	addrs := result["addrs"].([]any)
	if len(addrs) != 1 || !fakePrefix.Contains(netip.MustParseAddr(addrs[0].(string))) {
		t.Fatalf("expected one address from %v, got %v", fakePrefix, addrs)
	}
	return addrs[0].(string)
}

func gatewayPort(port int) string { return fmt.Sprintf("%s:%d", capturedGateway, port) }

func TestDirectRoundTrip(t *testing.T) {
	need(t, "sbx-run", "pasta")
	_, port, _ := net.SplitHostPort(echo(t))
	e := startEgress(t, map[string]any{"kind": "direct"}, true)
	e.wait(t, 0, 5*time.Second, state("up"))
	s := startSandbox(t, e, "a")
	noLinks(t, s, "lo", "tun0")
	if got := s.ok("tcp", capturedGateway+":"+port, "hello")["data"]; got != "hello\n" {
		t.Fatalf("echo %q", got)
	}
	s.ok("bulk", capturedGateway+":"+port, "1048576")
}

func TestProxiesCarryEverythingAndLeakNothing(t *testing.T) {
	for _, kind := range []string{"socks5", "http"} {
		t.Run(kind, func(t *testing.T) {
			need(t, "sbx-run", "pasta")
			bait := canary(t)
			proxy := startProxy(t, kind, "127.0.0.1:0", "user", "secret pass", map[string]string{"name:echo.test:443": echo(t)})
			e := startEgress(t, map[string]any{"kind": kind, "address": gatewayPort(proxy.port()), "username": "user", "password": "secret pass"}, true)
			e.wait(t, 0, 5*time.Second, state("up"))
			for _, file := range []string{"cmdline", "environ"} {
				data, err := os.ReadFile(fmt.Sprintf("/proc/%d/%s", e.cmd.Process.Pid, file))
				if err != nil || strings.Contains(string(data), "secret pass") {
					t.Fatalf("the password is in the daemon's %s (%v)", file, err)
				}
			}
			s := startSandbox(t, e, "a")
			noLinks(t, s, "lo", "tun0")
			addr := fakeAddr(t, s.ok("resolve", "udp", "10.0.2.3:53", "echo.test"))
			if again := fakeAddr(t, s.ok("resolve", "tcp", "10.0.2.3:53", "echo.test")); again != addr {
				t.Fatalf("UDP gave %s, TCP %s", addr, again)
			}
			fakeAddr(t, s.ok("resolve", "udp", gatewayPort(53), "elsewhere.test"))
			if got := s.ok("tcp", addr+":443", "through the proxy")["data"]; got != "through the proxy\n" {
				t.Fatalf("echo %q", got)
			}
			s.ok("bulk", addr+":443", "1048576")
			s.fails("tcp", gatewayPort(bait.port()), "leak")
			s.fails("udp", gatewayPort(bait.port()), "leak")
			s.fails("tcp", "198.18.200.200:443", "unknown")
			if err := s.fails("tcp", "[2001:db8::1]:443", "leak"); !strings.Contains(err, "unreachable") {
				t.Fatalf("IPv6: %s", err)
			}
			s.stop()
			e.stop()
			onlyThrough(t, readPcap(t, e.pcap), 6, proxy.port())
			if n := bait.count.Load(); n != 0 {
				t.Fatalf("the canary was reached %d times", n)
			}
			seen := proxy.seen()
			if !slices.Contains(seen, "name:echo.test:443") {
				t.Fatalf("the proxy saw %v", seen)
			}
			for _, target := range seen {
				if strings.Contains(target, "198.18.") || strings.Contains(target, "elsewhere") {
					t.Fatalf("the proxy was asked for %s", target)
				}
			}
		})
	}
}

func TestWireguardCarriesEverythingAndLeaksNothing(t *testing.T) {
	need(t, "sbx-run", "pasta")
	bait := canary(t)
	w := newWg(t)
	e := startEgress(t, map[string]any{"kind": "wireguard", "config": w.config(capturedGateway)}, true)
	e.wait(t, 0, 10*time.Second, state("up"))
	s := startSandbox(t, e, "a")
	noLinks(t, s, "lo", "tun0")
	for _, network := range []string{"udp", "tcp"} {
		if got := s.ok("resolve", network, "10.0.2.3:53", "echo.test")["addrs"]; fmt.Sprint(got) != "["+peerAddr+"]" {
			t.Fatalf("%s DNS through the tunnel: %v", network, got)
		}
	}
	if got := s.ok("tcp", peerAddr+":7", "through the tunnel")["data"]; got != "through the tunnel\n" {
		t.Fatalf("echo %q", got)
	}
	s.ok("bulk", peerAddr+":7", "1048576")
	if who := s.ok("tcp", peerAddr+":8")["data"].(string); !strings.HasPrefix(who, tunnelAddr+":") {
		t.Fatalf("the peer saw %q", who)
	}
	s.fails("tcp", gatewayPort(bait.port()), "leak")
	s.fails("udp", gatewayPort(bait.port()), "leak")
	s.fails("resolve", "udp", gatewayPort(53), "leak.test")
	s.stop()
	e.stop()
	onlyThrough(t, readPcap(t, e.pcap), 17, w.port)
	if n := bait.count.Load(); n != 0 {
		t.Fatalf("the canary was reached %d times", n)
	}
	var names []string
	w.peer.mu.Lock()
	for _, event := range w.peer.events {
		if event["event"] == "dns" {
			names = append(names, event["name"].(string))
		}
	}
	w.peer.mu.Unlock()
	if !slices.Equal(names, []string{"echo.test", "echo.test"}) {
		t.Fatalf("the peer's resolver saw %v", names)
	}
}

func TestProxyDownCutsFlowsUntilItIsBack(t *testing.T) {
	need(t, "sbx-run")
	names := map[string]string{"name:echo.test:443": echo(t)}
	proxy := startProxy(t, "socks5", "127.0.0.1:0", "", "", names)
	address := proxy.listener.Addr().String()
	e := startEgress(t, map[string]any{"kind": "socks5", "address": address}, false)
	e.wait(t, 0, 5*time.Second, state("up"))
	s := startSandbox(t, e, "a")
	addr := fakeAddr(t, s.ok("resolve", "udp", "10.0.2.3:53", "echo.test")) + ":443"
	s.ok("tcp", addr, "before")
	mark := e.mark()
	proxy.listener.Close()
	s.fails("tcp", addr, "while down")
	down := e.wait(t, mark, 5*time.Second, state("down"))
	if reason, _ := down["reason"].(string); !strings.Contains(reason, "connecting to the socks5 proxy") {
		t.Fatalf("reason %q", reason)
	}
	noLinks(t, s, "lo", "tun0")
	mark = e.mark()
	startProxy(t, "socks5", address, "", "", names)
	e.wait(t, mark, 10*time.Second, state("up"))
	s.ok("tcp", addr, "after")
}

func TestWireguardDownCutsFlowsUntilItIsBack(t *testing.T) {
	need(t, "sbx-run")
	bait := canary(t)
	w := newWg(t)
	e := startEgress(t, map[string]any{"kind": "wireguard", "config": w.config("127.0.0.1")}, false)
	e.wait(t, 0, 10*time.Second, state("up"))
	s := startSandbox(t, e, "a")
	s.ok("tcp", peerAddr+":7", "before")
	mark := e.mark()
	w.peer.stop()
	deadline := time.Now().Add(60 * time.Second)
	for {
		s.fails("tcp", peerAddr+":7", "while down")
		s.fails("tcp", gatewayPort(bait.port()), "leak")
		e.mu.Lock()
		down := slices.ContainsFunc(e.events[mark:], state("down"))
		e.mu.Unlock()
		if down {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("no down state; stderr %s", e.log())
		}
	}
	if reason, _ := e.wait(t, mark, time.Second, state("down"))["reason"].(string); !strings.Contains(reason, "no handshake") {
		t.Fatalf("reason %q", reason)
	}
	mark = e.mark()
	startPeer(t, w)
	deadline = time.Now().Add(30 * time.Second)
	for s.do("tcp", peerAddr+":7", "after")["error"] != nil {
		if time.Now().After(deadline) {
			t.Fatalf("the tunnel did not come back; stderr %s", e.log())
		}
	}
	e.wait(t, mark, 5*time.Second, state("up"))
	if n := bait.count.Load(); n != 0 {
		t.Fatalf("the canary was reached %d times", n)
	}
}

func TestADeadDaemonLeavesNoRoute(t *testing.T) {
	need(t, "sbx-run")
	names := map[string]string{"name:echo.test:443": echo(t)}
	proxy := startProxy(t, "socks5", "127.0.0.1:0", "", "", names)
	e := startEgress(t, map[string]any{"kind": "socks5", "address": proxy.listener.Addr().String()}, false)
	s := startSandbox(t, e, "a")
	addr := fakeAddr(t, s.ok("resolve", "udp", "10.0.2.3:53", "echo.test")) + ":443"
	s.ok("tcp", addr, "before")
	e.cmd.Process.Kill()
	<-e.done
	deadline := time.Now().Add(5 * time.Second)
	for {
		if links := fmt.Sprint(s.ok("links")["links"]); links == "[lo]" {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("tun0 outlived the daemon")
		}
		time.Sleep(50 * time.Millisecond)
	}
	if err := s.fails("tcp", addr, "after"); !strings.Contains(err, "unreachable") {
		t.Fatalf("after the daemon died: %s", err)
	}
}

func TestSandboxesShareATunnelWithoutSeeingEachOther(t *testing.T) {
	need(t, "sbx-run")
	w := newWg(t)
	e := startEgress(t, map[string]any{"kind": "wireguard", "config": w.config("127.0.0.1")}, false)
	e.wait(t, 0, 10*time.Second, state("up"))
	a := startSandbox(t, e, "a")
	b := startSandbox(t, e, "b")
	a.ok("listen", "9000")
	fromA, fromB := a.mark(), b.mark()
	fmt.Fprintln(a.stdin, "bulk", peerAddr+":7", "4194304")
	fmt.Fprintln(b.stdin, "bulk", peerAddr+":7", "4194304")
	for _, result := range []map[string]any{a.wait(t, fromA, 60*time.Second, hasResult), b.wait(t, fromB, 60*time.Second, hasResult)} {
		if result["error"] != nil {
			t.Fatalf("concurrent echo: %v", result["error"])
		}
	}
	whoA := a.ok("tcp", peerAddr+":8")["data"].(string)
	whoB := b.ok("tcp", peerAddr+":8")["data"].(string)
	if !strings.HasPrefix(whoA, tunnelAddr+":") || !strings.HasPrefix(whoB, tunnelAddr+":") || whoA == whoB {
		t.Fatalf("the peer saw %q and %q", whoA, whoB)
	}
	b.fails("tcp", tunnelAddr+":9000", "from b")
	if probe := b.ok("tcp", peerAddr+":9", tunnelAddr+":9000")["data"].(string); !strings.HasPrefix(probe, "closed") {
		t.Fatalf("the peer reached into the tunnel: %q", probe)
	}
	if count := a.ok("accepted", "9000")["count"]; count != float64(0) {
		t.Fatalf("a's listener was reached %v times", count)
	}
}

func TestATargetTheProxyCannotReachLeavesItUp(t *testing.T) {
	for _, kind := range []string{"socks5", "http"} {
		t.Run(kind, func(t *testing.T) {
			need(t, "sbx-run")
			names := map[string]string{"name:echo.test:443": echo(t), "name:slow.test:443": "gives up"}
			proxy := startProxy(t, kind, "127.0.0.1:0", "", "", names)
			e := startEgress(t, map[string]any{"kind": kind, "address": proxy.listener.Addr().String()}, false)
			e.wait(t, 0, 5*time.Second, state("up"))
			s := startSandbox(t, e, "a")
			slow := fakeAddr(t, s.ok("resolve", "udp", "10.0.2.3:53", "slow.test")) + ":443"
			mark := e.mark()
			s.fails("tcp", slow, "the proxy gives up")
			time.Sleep(500 * time.Millisecond)
			e.mu.Lock()
			down := slices.ContainsFunc(e.events[mark:], state("down"))
			e.mu.Unlock()
			if down {
				t.Fatal("a target the proxy could not reach took the proxy down")
			}
			s.ok("tcp", fakeAddr(t, s.ok("resolve", "udp", "10.0.2.3:53", "echo.test"))+":443", "still up")
		})
	}
}

func TestHostPortsNextToEgress(t *testing.T) {
	need(t, "sbx-run", "pasta")
	bait := canary(t)
	_, port, _ := net.SplitHostPort(echo(t))
	names := map[string]string{"name:echo.test:443": echo(t)}
	proxy := startProxy(t, "socks5", "127.0.0.1:0", "", "", names)
	e := startEgress(t, map[string]any{"kind": "socks5", "address": proxy.listener.Addr().String()}, false)
	s := startSandbox(t, e, "a", "pasta", "--quiet", "--splice-only", "-t", "none", "-u", "none", "-T", port, "-U", "none")
	if got := s.ok("tcp", "127.0.0.1:"+port, "host port")["data"]; got != "host port\n" {
		t.Fatalf("echo %q", got)
	}
	s.fails("tcp", fmt.Sprintf("127.0.0.1:%d", bait.port()), "other host port")
	s.ok("tcp", fakeAddr(t, s.ok("resolve", "udp", "10.0.2.3:53", "echo.test"))+":443", "egress")
	if n := bait.count.Load(); n != 0 {
		t.Fatalf("the canary was reached %d times", n)
	}
}

func TestAMullvadShapedConfig(t *testing.T) {
	private, public := newKeypair(t), newKeypair(t)
	cfg, err := parseWgQuick(fmt.Sprintf(`[Interface]
# Device: Quick Fox
PrivateKey = %s
Address = 10.64.12.34/32,fc00:bbbb:bbbb:bb01::c:1234/128
DNS = 10.64.0.1

[Peer]
PersistentKeepalive = 15
PublicKey = %s
AllowedIPs = 0.0.0.0/0,::0/0
Endpoint = 185.65.134.66:51820
`, private.private, public.public))
	if err != nil {
		t.Fatal(err)
	}
	if fmt.Sprint(cfg.addresses) != "[10.64.12.34 fc00:bbbb:bbbb:bb01::c:1234]" || fmt.Sprint(cfg.dns) != "[10.64.0.1]" || cfg.mtu != 1420 {
		t.Fatalf("parsed %v %v %d", cfg.addresses, cfg.dns, cfg.mtu)
	}
	lines := strings.Split(strings.TrimSpace(cfg.uapi), "\n")
	want := []string{"private_key=", "replace_peers=true", "public_key=", "replace_allowed_ips=true",
		"persistent_keepalive_interval=15", "allowed_ip=0.0.0.0/0", "allowed_ip=::/0", "endpoint=185.65.134.66:51820"}
	if len(lines) != len(want) {
		t.Fatalf("uapi %q", lines)
	}
	for i, prefix := range want {
		if !strings.HasPrefix(lines[i], prefix) {
			t.Fatalf("line %d is %q, want %q", i, lines[i], prefix)
		}
	}
	w := &wireguard{cfg: cfg}
	if resolver, ok := w.resolver(); !ok || resolver.String() != "10.64.0.1:53" {
		t.Fatalf("resolver %v", resolver)
	}
	if _, err := parseWgQuick("[Interface]\nPrivateKey = " + private.private + "\nAddress = 10.0.0.2/32\n"); err == nil {
		t.Fatal("a configuration without a peer was taken")
	}
	if _, err := parseWgQuick("[Interface]\nPrivateKey = short\nAddress = 10.0.0.2/32\n[Peer]\nPublicKey = " + public.public + "\n"); err == nil {
		t.Fatal("a bad key was taken")
	}
}

func TestConfigErrorsDoNotQuoteTheConfig(t *testing.T) {
	key := newKeypair(t)
	for _, config := range []string{
		"[Interface]\n" + key.private + "\n",
		"[Interface]\nPrivateKey = " + key.private + "\n" + key.private + "\n",
		"[" + key.private + "\n",
		"[Interface]\n" + strings.TrimSuffix(key.private, "=") + " = x\n",
	} {
		_, err := parseWgQuick(config)
		if err == nil {
			t.Fatalf("%q was taken", config)
		}
		if bare := strings.TrimRight(key.private, "="); strings.Contains(err.Error(), bare[:16]) {
			t.Fatalf("the error quotes the key: %v", err)
		}
		if !strings.HasPrefix(err.Error(), "line ") {
			t.Fatalf("the error has no line number: %v", err)
		}
	}
}
