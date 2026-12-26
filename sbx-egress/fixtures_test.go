package main

import (
	"bufio"
	"bytes"
	"context"
	cryptorand "crypto/rand"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	mrand "math/rand/v2"
	"net"
	"net/http"
	"net/netip"
	"os"
	"os/exec"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"golang.org/x/crypto/curve25519"
	"golang.org/x/net/dns/dnsmessage"
)

func TestMain(m *testing.M) {
	if os.Getenv("SBX_EGRESS_TEST_MAIN") == "1" && len(os.Args) > 1 {
		if os.Args[1] == "client" {
			client()
			os.Exit(0)
		}
		main()
		os.Exit(0)
	}
	os.Exit(m.Run())
}

func need(t *testing.T, programs ...string) {
	t.Helper()
	for _, program := range programs {
		if _, err := exec.LookPath(program); err != nil {
			t.Skipf("%s is not on PATH", program)
		}
	}
}

type proc struct {
	cmd    *exec.Cmd
	stdin  io.WriteCloser
	mu     sync.Mutex
	events []map[string]any
	stderr bytes.Buffer
	done   chan struct{}
}

func start(t *testing.T, args ...string) *proc {
	t.Helper()
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	for i, arg := range args {
		if arg == "@self" {
			args[i] = self
		}
	}
	p := &proc{cmd: exec.Command(args[0], args[1:]...), done: make(chan struct{})}
	p.cmd.Env = append(os.Environ(), "SBX_EGRESS_TEST_MAIN=1")
	p.stdin, _ = p.cmd.StdinPipe()
	stdout, _ := p.cmd.StdoutPipe()
	p.cmd.Stderr = &lockedWriter{p: p}
	if err := p.cmd.Start(); err != nil {
		t.Fatal(err)
	}
	go func() {
		scanner := bufio.NewScanner(stdout)
		scanner.Buffer(make([]byte, 1<<20), 1<<24)
		for scanner.Scan() {
			var event map[string]any
			if json.Unmarshal(scanner.Bytes(), &event) == nil {
				p.mu.Lock()
				p.events = append(p.events, event)
				p.mu.Unlock()
			}
		}
		p.cmd.Wait()
		close(p.done)
	}()
	t.Cleanup(func() { p.stop() })
	return p
}

type lockedWriter struct{ p *proc }

func (w *lockedWriter) Write(b []byte) (int, error) {
	w.p.mu.Lock()
	defer w.p.mu.Unlock()
	return w.p.stderr.Write(b)
}

func (p *proc) stop() {
	p.stdin.Close()
	select {
	case <-p.done:
	case <-time.After(5 * time.Second):
		p.cmd.Process.Kill()
		<-p.done
	}
}

func (p *proc) log() string {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.stderr.String()
}

func (p *proc) mark() int {
	p.mu.Lock()
	defer p.mu.Unlock()
	return len(p.events)
}

func (p *proc) wait(t *testing.T, from int, timeout time.Duration, match func(map[string]any) bool) map[string]any {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for {
		exited := false
		select {
		case <-p.done:
			exited = true
		default:
		}
		p.mu.Lock()
		for _, event := range p.events[min(from, len(p.events)):] {
			if match(event) {
				p.mu.Unlock()
				return event
			}
		}
		events, _ := json.Marshal(p.events)
		p.mu.Unlock()
		if exited {
			t.Fatalf("%s exited; events %s; stderr %s", p.cmd.Args[0], events, p.log())
		}
		if time.Now().After(deadline) {
			t.Fatalf("timed out; events %s; stderr %s", events, p.log())
		}
		time.Sleep(20 * time.Millisecond)
	}
}

func is(key, value string) func(map[string]any) bool {
	return func(event map[string]any) bool { return event[key] == value }
}

func state(value string) func(map[string]any) bool {
	return func(event map[string]any) bool { return event["event"] == "state" && event["state"] == value }
}

type egress struct {
	*proc
	control string
	pcap    string
}

const capturedGateway = "10.9.0.1"

func startEgress(t *testing.T, dialer map[string]any, captured bool) *egress {
	t.Helper()
	return startEgressWith(t, map[string]any{"dialer": dialer}, captured)
}

func startEgressWith(t *testing.T, config map[string]any, captured bool) *egress {
	t.Helper()
	dir := t.TempDir()
	e := &egress{control: dir + "/control"}
	args := []string{"@self", "serve", "--control", e.control}
	if captured {
		e.pcap = dir + "/egress.pcap"
		args = append([]string{"sbx-run", "unshare", "--map-root-user", "--net", "--attach",
			"pasta", "--quiet", "--config-net", "-4", "--pcap", e.pcap,
			"-a", "10.9.0.2", "-n", "24", "-g", capturedGateway,
			"-t", "none", "-u", "none", "-T", "none", "-U", "none", ";", "--"}, args...)
	}
	e.proc = start(t, args...)
	line, _ := json.Marshal(config)
	e.stdin.Write(append(line, '\n'))
	e.wait(t, 0, 10*time.Second, is("event", "ready"))
	return e
}

type sandbox struct {
	*proc
	t *testing.T
}

func startSandbox(t *testing.T, e *egress, id string, before ...string) *sandbox {
	t.Helper()
	args := []string{"sbx-run", "unshare", "--map-root-user", "--net", "--pid", "--mount-proc", "--attach",
		"@self", "attach", "--control", e.control, "--id", id}
	args = append(append(args, before...), ";", "--", "@self", "client")
	p := start(t, args...)
	p.wait(t, 0, 15*time.Second, is("event", "ready"))
	e.wait(t, 0, 5*time.Second, func(event map[string]any) bool {
		return event["event"] == "attached" && event["id"] == id
	})
	return &sandbox{proc: p, t: t}
}

func (s *sandbox) do(command ...string) map[string]any {
	s.t.Helper()
	from := s.mark()
	fmt.Fprintln(s.stdin, strings.Join(command, " "))
	return s.wait(s.t, from, 60*time.Second, func(event map[string]any) bool { return event["result"] != nil })
}

func (s *sandbox) ok(command ...string) map[string]any {
	s.t.Helper()
	result := s.do(command...)
	if result["error"] != nil {
		s.t.Fatalf("%v: %v", command, result["error"])
	}
	return result
}

func (s *sandbox) fails(command ...string) string {
	s.t.Helper()
	result := s.do(command...)
	if result["error"] == nil {
		s.t.Fatalf("%v succeeded: %v", command, result)
	}
	return result["error"].(string)
}

func client() {
	out := json.NewEncoder(os.Stdout)
	out.Encode(map[string]any{"event": "ready"})
	accepted := map[string]*atomic.Int64{}
	scanner := bufio.NewScanner(os.Stdin)
	for scanner.Scan() {
		f := strings.Fields(scanner.Text())
		result := map[string]any{"result": f[0]}
		var err error
		switch f[0] {
		case "tcp":
			var data string
			data, err = clientTCP(f[1], strings.Join(f[2:], " ")+"\n")
			result["data"] = data
		case "bulk":
			size, _ := strconv.Atoi(f[2])
			err = clientBulk(f[1], size)
		case "udp":
			var data string
			data, err = clientUDP(f[1], f[2])
			result["data"] = data
		case "resolve":
			var addrs []string
			addrs, err = clientResolve(f[1], f[2], f[3])
			result["addrs"] = addrs
		case "listen":
			var listener net.Listener
			listener, err = net.Listen("tcp", ":"+f[1])
			if err == nil {
				count := &atomic.Int64{}
				accepted[f[1]] = count
				go func() {
					for {
						c, err := listener.Accept()
						if err != nil {
							return
						}
						count.Add(1)
						c.Close()
					}
				}()
			}
		case "accepted":
			result["count"] = accepted[f[1]].Load()
		case "links":
			var interfaces []net.Interface
			interfaces, err = net.Interfaces()
			names := []string{}
			for _, i := range interfaces {
				names = append(names, i.Name)
			}
			slices.Sort(names)
			result["links"] = names
		}
		if err != nil {
			result["error"] = err.Error()
		}
		out.Encode(result)
	}
}

func clientTCP(address, payload string) (string, error) {
	c, err := net.DialTimeout("tcp", address, 5*time.Second)
	if err != nil {
		return "", err
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(10 * time.Second))
	if _, err := io.WriteString(c, payload); err != nil {
		return "", err
	}
	c.(*net.TCPConn).CloseWrite()
	data, err := io.ReadAll(c)
	return string(data), err
}

func clientBulk(address string, size int) error {
	c, err := net.DialTimeout("tcp", address, 5*time.Second)
	if err != nil {
		return err
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(60 * time.Second))
	sent := make([]byte, size)
	cryptorand.Read(sent)
	go func() {
		c.Write(sent)
		c.(*net.TCPConn).CloseWrite()
	}()
	got, err := io.ReadAll(c)
	if err != nil {
		return err
	}
	if !bytes.Equal(got, sent) {
		return fmt.Errorf("sent %d bytes, got %d different ones back", len(sent), len(got))
	}
	return nil
}

func clientUDP(address, payload string) (string, error) {
	c, err := net.Dial("udp", address)
	if err != nil {
		return "", err
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(2 * time.Second))
	if _, err := io.WriteString(c, payload); err != nil {
		return "", err
	}
	buf := make([]byte, 65535)
	n, err := c.Read(buf)
	return string(buf[:n]), err
}

func clientResolve(network, server, name string) ([]string, error) {
	b := dnsmessage.NewBuilder(nil, dnsmessage.Header{ID: uint16(mrand.Uint32()), RecursionDesired: true})
	b.StartQuestions()
	b.Question(dnsmessage.Question{Name: dnsmessage.MustNewName(name + "."), Type: dnsmessage.TypeA, Class: dnsmessage.ClassINET})
	query, err := b.Finish()
	if err != nil {
		return nil, err
	}
	c, err := net.DialTimeout(network, server, 3*time.Second)
	if err != nil {
		return nil, err
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(3 * time.Second))
	var answer []byte
	if network == "tcp" {
		if _, err := c.Write(append(binary.BigEndian.AppendUint16(nil, uint16(len(query))), query...)); err != nil {
			return nil, err
		}
		var size [2]byte
		if _, err := io.ReadFull(c, size[:]); err != nil {
			return nil, err
		}
		answer = make([]byte, binary.BigEndian.Uint16(size[:]))
		if _, err := io.ReadFull(c, answer); err != nil {
			return nil, err
		}
	} else {
		if _, err := c.Write(query); err != nil {
			return nil, err
		}
		answer = make([]byte, 65535)
		n, err := c.Read(answer)
		if err != nil {
			return nil, err
		}
		answer = answer[:n]
	}
	var p dnsmessage.Parser
	h, err := p.Start(answer)
	if err != nil {
		return nil, err
	}
	if h.RCode != dnsmessage.RCodeSuccess {
		return nil, fmt.Errorf("rcode %v", h.RCode)
	}
	p.SkipAllQuestions()
	addrs := []string{}
	for {
		header, err := p.AnswerHeader()
		if err != nil {
			break
		}
		if header.Type == dnsmessage.TypeA {
			a, _ := p.AResource()
			addrs = append(addrs, netip.AddrFrom4(a.A).String())
		} else {
			p.SkipAnswer()
		}
	}
	return addrs, nil
}

type counter struct {
	listener net.Listener
	packets  net.PacketConn
	count    atomic.Int64
}

func canary(t *testing.T) *counter {
	t.Helper()
	c := &counter{}
	var err error
	if c.listener, err = net.Listen("tcp", "127.0.0.1:0"); err != nil {
		t.Fatal(err)
	}
	port := c.listener.Addr().(*net.TCPAddr).Port
	if c.packets, err = net.ListenPacket("udp", fmt.Sprintf("127.0.0.1:%d", port)); err != nil {
		t.Fatal(err)
	}
	go func() {
		for {
			conn, err := c.listener.Accept()
			if err != nil {
				return
			}
			c.count.Add(1)
			conn.Close()
		}
	}()
	go func() {
		buf := make([]byte, 65535)
		for {
			if _, _, err := c.packets.ReadFrom(buf); err != nil {
				return
			}
			c.count.Add(1)
		}
	}()
	t.Cleanup(func() {
		c.listener.Close()
		c.packets.Close()
	})
	return c
}

func (c *counter) port() int { return c.listener.Addr().(*net.TCPAddr).Port }

func echo(t *testing.T) string {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { listener.Close() })
	go func() {
		for {
			c, err := listener.Accept()
			if err != nil {
				return
			}
			go func() {
				defer c.Close()
				io.Copy(c, c)
				c.(*net.TCPConn).CloseWrite()
			}()
		}
	}()
	return listener.Addr().String()
}

type fixtureProxy struct {
	listener net.Listener
	kind     string
	username string
	password string
	names    map[string]string
	mu       sync.Mutex
	targets  []string
}

func startProxy(t *testing.T, kind, address, username, password string, names map[string]string) *fixtureProxy {
	t.Helper()
	listener, err := net.Listen("tcp", address)
	if err != nil {
		t.Fatal(err)
	}
	p := &fixtureProxy{listener: listener, kind: kind, username: username, password: password, names: names}
	t.Cleanup(func() { listener.Close() })
	go func() {
		for {
			c, err := listener.Accept()
			if err != nil {
				return
			}
			go p.serve(c)
		}
	}()
	return p
}

func (p *fixtureProxy) port() int { return p.listener.Addr().(*net.TCPAddr).Port }

func (p *fixtureProxy) seen() []string {
	p.mu.Lock()
	defer p.mu.Unlock()
	return append([]string(nil), p.targets...)
}

func (p *fixtureProxy) record(target string) string {
	p.mu.Lock()
	p.targets = append(p.targets, target)
	p.mu.Unlock()
	return p.names[target]
}

func (p *fixtureProxy) serve(c net.Conn) {
	defer c.Close()
	c.SetDeadline(time.Now().Add(10 * time.Second))
	var upstream net.Conn
	var err error
	if p.kind == "socks5" {
		upstream, err = p.socks(c)
	} else {
		upstream, err = p.http(c)
	}
	if err != nil || upstream == nil {
		return
	}
	c.SetDeadline(time.Time{})
	relay(context.Background(), c, upstream)
}

func (p *fixtureProxy) socks(c net.Conn) (net.Conn, error) {
	head := make([]byte, 2)
	if _, err := io.ReadFull(c, head); err != nil {
		return nil, err
	}
	methods := make([]byte, head[1])
	io.ReadFull(c, methods)
	want := byte(0)
	if p.username != "" {
		want = 2
	}
	if !bytes.Contains(methods, []byte{want}) {
		c.Write([]byte{5, 0xff})
		return nil, errors.New("method")
	}
	c.Write([]byte{5, want})
	if want == 2 {
		r := bufio.NewReader(c)
		version, _ := r.ReadByte()
		ulen, _ := r.ReadByte()
		user := make([]byte, ulen)
		io.ReadFull(r, user)
		plen, _ := r.ReadByte()
		pass := make([]byte, plen)
		io.ReadFull(r, pass)
		if version != 1 || string(user) != p.username || string(pass) != p.password {
			c.Write([]byte{1, 1})
			return nil, errors.New("auth")
		}
		c.Write([]byte{1, 0})
	}
	request := make([]byte, 4)
	if _, err := io.ReadFull(c, request); err != nil {
		return nil, err
	}
	var host string
	switch request[3] {
	case 1:
		addr := make([]byte, 4)
		io.ReadFull(c, addr)
		host = net.IP(addr).String()
	case 3:
		size := make([]byte, 1)
		io.ReadFull(c, size)
		name := make([]byte, size[0])
		io.ReadFull(c, name)
		host = "name:" + string(name)
	default:
		return nil, errors.New("address type")
	}
	port := make([]byte, 2)
	io.ReadFull(c, port)
	target := host + ":" + strconv.Itoa(int(binary.BigEndian.Uint16(port)))
	address := p.record(target)
	if address == "gives up" {
		c.SetDeadline(time.Now().Add(time.Second))
		io.Copy(io.Discard, c)
		return nil, nil
	}
	if address == "" {
		c.Write([]byte{5, 2, 0, 1, 0, 0, 0, 0, 0, 0})
		return nil, nil
	}
	upstream, err := net.Dial("tcp", address)
	if err != nil {
		c.Write([]byte{5, 5, 0, 1, 0, 0, 0, 0, 0, 0})
		return nil, nil
	}
	c.Write([]byte{5, 0, 0, 1, 127, 0, 0, 1, 0, 0})
	return upstream, nil
}

func (p *fixtureProxy) http(c net.Conn) (net.Conn, error) {
	r := bufio.NewReader(c)
	request, err := http.ReadRequest(r)
	if err != nil {
		return nil, err
	}
	if p.username != "" {
		want := "Basic " + base64.StdEncoding.EncodeToString([]byte(p.username+":"+p.password))
		if request.Header.Get("Proxy-Authorization") != want {
			io.WriteString(c, "HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
			return nil, nil
		}
	}
	if request.Method != http.MethodConnect || !strings.HasSuffix(request.Host, ":443") {
		io.WriteString(c, "HTTP/1.1 403 Forbidden\r\n\r\n")
		return nil, nil
	}
	target := request.Host
	if host, _, _ := net.SplitHostPort(target); net.ParseIP(host) == nil {
		target = "name:" + target
	}
	address := p.record(target)
	if address == "gives up" {
		c.SetDeadline(time.Now().Add(time.Second))
		io.Copy(io.Discard, c)
		return nil, nil
	}
	if address == "" {
		io.WriteString(c, "HTTP/1.1 502 Bad Gateway\r\n\r\n")
		return nil, nil
	}
	upstream, err := net.Dial("tcp", address)
	if err != nil {
		io.WriteString(c, "HTTP/1.1 502 Bad Gateway\r\n\r\n")
		return nil, nil
	}
	io.WriteString(c, "HTTP/1.1 200 Connection established\r\n\r\n")
	return upstream, nil
}

type keypair struct{ private, public string }

func newKeypair(t *testing.T) keypair {
	t.Helper()
	var private [32]byte
	if _, err := cryptorand.Read(private[:]); err != nil {
		t.Fatal(err)
	}
	private[0] &= 248
	private[31] = (private[31] & 127) | 64
	public, err := curve25519.X25519(private[:], curve25519.Basepoint)
	if err != nil {
		t.Fatal(err)
	}
	return keypair{base64.StdEncoding.EncodeToString(private[:]), base64.StdEncoding.EncodeToString(public)}
}

type wgFixture struct {
	client keypair
	server keypair
	peer   *proc
	port   int
}

const (
	peerAddr   = "10.66.0.1"
	tunnelAddr = "10.66.0.2"
)

func startPeer(t *testing.T, w *wgFixture) {
	t.Helper()
	listen := ""
	if w.port != 0 {
		listen = fmt.Sprintf("ListenPort = %d\n", w.port)
	}
	config := fmt.Sprintf("[Interface]\nPrivateKey = %s\nAddress = %s/24\n%s\n[Peer]\nPublicKey = %s\nAllowedIPs = %s/32\nPersistentKeepalive = 0\n",
		w.server.private, peerAddr, listen, w.client.public, tunnelAddr)
	w.peer = start(t, "@self", "peer")
	line, _ := json.Marshal(map[string]any{"config": config, "records": map[string]string{"echo.test": peerAddr}})
	w.peer.stdin.Write(append(line, '\n'))
	ready := w.peer.wait(t, 0, 10*time.Second, is("event", "ready"))
	w.port = int(ready["port"].(float64))
}

func newWg(t *testing.T) *wgFixture {
	w := &wgFixture{client: newKeypair(t), server: newKeypair(t)}
	startPeer(t, w)
	return w
}

func (w *wgFixture) config(host string) string {
	return fmt.Sprintf("[Interface]\nPrivateKey = %s\nAddress = %s/32\nDNS = %s\n\n[Peer]\nPublicKey = %s\nAllowedIPs = 0.0.0.0/0\nEndpoint = %s:%d\n",
		w.client.private, tunnelAddr, peerAddr, w.server.public, host, w.port)
}

type packet struct {
	family string
	proto  int
	src    netip.AddrPort
	dst    netip.AddrPort
}

func (p packet) String() string {
	return fmt.Sprintf("%s proto %d %s -> %s", p.family, p.proto, p.src, p.dst)
}

func readPcap(t *testing.T, path string) []packet {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(data) < 24 || binary.LittleEndian.Uint32(data) != 0xa1b2c3d4 || binary.LittleEndian.Uint32(data[20:]) != 1 {
		t.Fatalf("not a little-endian Ethernet pcap: % x", data[:min(24, len(data))])
	}
	var packets []packet
	for rest := data[24:]; len(rest) >= 16; {
		size := int(binary.LittleEndian.Uint32(rest[8:]))
		frame := rest[16 : 16+size]
		rest = rest[16+size:]
		if len(frame) < 14 {
			continue
		}
		payload := frame[14:]
		switch binary.BigEndian.Uint16(frame[12:]) {
		case 0x0806:
			packets = append(packets, packet{family: "arp"})
		case 0x0800:
			ihl := int(payload[0]&15) * 4
			src, _ := netip.AddrFromSlice(payload[12:16])
			dst, _ := netip.AddrFromSlice(payload[16:20])
			p := packet{family: "ipv4", proto: int(payload[9]), src: netip.AddrPortFrom(src, 0), dst: netip.AddrPortFrom(dst, 0)}
			if (p.proto == 6 || p.proto == 17) && len(payload) >= ihl+4 {
				p.src = netip.AddrPortFrom(src, binary.BigEndian.Uint16(payload[ihl:]))
				p.dst = netip.AddrPortFrom(dst, binary.BigEndian.Uint16(payload[ihl+2:]))
			}
			packets = append(packets, p)
		case 0x86dd:
			next := int(payload[6])
			if next == 0 && len(payload) > 40 {
				next = int(payload[40])
			}
			src, _ := netip.AddrFromSlice(payload[8:24])
			dst, _ := netip.AddrFromSlice(payload[24:40])
			packets = append(packets, packet{family: "ipv6", proto: next, src: netip.AddrPortFrom(src, 0), dst: netip.AddrPortFrom(dst, 0)})
		default:
			packets = append(packets, packet{family: fmt.Sprintf("ethertype %#x", binary.BigEndian.Uint16(frame[12:]))})
		}
	}
	return packets
}

func onlyThrough(t *testing.T, packets []packet, proto int, port int) {
	t.Helper()
	gateway := netip.MustParseAddr(capturedGateway)
	through := 0
	for _, p := range packets {
		switch {
		case p.family == "arp":
		case p.family == "ipv6" && p.proto == 58:
		case p.family == "ipv4" && p.proto == proto && p.dst == netip.AddrPortFrom(gateway, uint16(port)):
			through++
		case p.family == "ipv4" && p.proto == proto && p.src == netip.AddrPortFrom(gateway, uint16(port)):
			through++
		default:
			t.Errorf("a packet left outside the dialer: %v", p)
		}
	}
	if through == 0 {
		t.Errorf("the capture has no packets through the dialer: %v", packets)
	}
}
