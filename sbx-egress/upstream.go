package main

import (
	"bufio"
	"context"
	"encoding/base64"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/netip"
	"os"
	"strconv"
	"strings"
	"sync/atomic"
	"time"
)

const proxyMTU = 65520

type upstream interface {
	mtu() int
	dialTCP(ctx context.Context, host string, port uint16) (net.Conn, error)
	dialUDP(ctx context.Context, dst netip.AddrPort) (net.Conn, error)
	resolver() (netip.AddrPort, bool)
	fakeDNS() bool
	close()
}

func newUpstream(ctx context.Context, cfg dialerConfig, st *status) (upstream, error) {
	switch cfg.Kind {
	case "direct":
		return newDirect(cfg, st)
	case "socks5", "http":
		if cfg.Address == "" {
			return nil, fmt.Errorf("the %s dialer needs an address", cfg.Kind)
		}
		p := &proxy{kind: cfg.Kind, address: cfg.Address, username: cfg.Username, password: cfg.Password, status: st, ctx: ctx}
		if !p.probe() {
			p.startProbing()
		}
		return p, nil
	case "wireguard":
		return newWireguard(ctx, cfg.Config, st)
	}
	return nil, fmt.Errorf("unknown dialer %q", cfg.Kind)
}

type direct struct {
	dns    netip.AddrPort
	hasDNS bool
}

func newDirect(cfg dialerConfig, st *status) (*direct, error) {
	d := &direct{}
	server := cfg.DNS
	if server == "" {
		server = systemNameserver()
	}
	if server != "" {
		addr, err := parseHostPort(server, 53)
		if err != nil {
			return nil, fmt.Errorf("the DNS server: %w", err)
		}
		d.dns, d.hasDNS = addr, true
	}
	st.set("up", "")
	return d, nil
}

func systemNameserver() string {
	data, err := os.ReadFile("/etc/resolv.conf")
	if err != nil {
		return ""
	}
	for line := range strings.Lines(string(data)) {
		fields := strings.Fields(line)
		if len(fields) >= 2 && fields[0] == "nameserver" {
			return fields[1]
		}
	}
	return ""
}

func parseHostPort(s string, defaultPort uint16) (netip.AddrPort, error) {
	if addr, err := netip.ParseAddr(s); err == nil {
		return netip.AddrPortFrom(addr, defaultPort), nil
	}
	return netip.ParseAddrPort(s)
}

func (d *direct) mtu() int      { return proxyMTU }
func (d *direct) fakeDNS() bool { return false }
func (d *direct) close()        {}

func (d *direct) resolver() (netip.AddrPort, bool) { return d.dns, d.hasDNS }

func (d *direct) dialTCP(ctx context.Context, host string, port uint16) (net.Conn, error) {
	var dialer net.Dialer
	return dialer.DialContext(ctx, "tcp", net.JoinHostPort(host, strconv.Itoa(int(port))))
}

func (d *direct) dialUDP(ctx context.Context, dst netip.AddrPort) (net.Conn, error) {
	var dialer net.Dialer
	return dialer.DialContext(ctx, "udp", dst.String())
}

type proxy struct {
	kind     string
	address  string
	username string
	password string
	status   *status
	ctx      context.Context
	probing  atomic.Bool
}

type proxyDown struct{ err error }

func (e proxyDown) Error() string { return e.err.Error() }
func (e proxyDown) Unwrap() error { return e.err }

func (p *proxy) mtu() int                         { return proxyMTU }
func (p *proxy) fakeDNS() bool                    { return true }
func (p *proxy) resolver() (netip.AddrPort, bool) { return netip.AddrPort{}, false }
func (p *proxy) close()                           {}

func (p *proxy) dialUDP(context.Context, netip.AddrPort) (net.Conn, error) {
	return nil, errors.New("UDP does not go through a proxy")
}

func (p *proxy) dialTCP(ctx context.Context, host string, port uint16) (net.Conn, error) {
	c, err := p.connect(ctx, host, port)
	var down proxyDown
	switch {
	case errors.As(err, &down):
		p.down(down.err)
	default:
		p.status.set("up", "")
	}
	return c, err
}

func (p *proxy) down(err error) {
	p.status.set("down", err.Error())
	p.startProbing()
}

func (p *proxy) startProbing() {
	if p.probing.CompareAndSwap(false, true) {
		go func() {
			defer p.probing.Store(false)
			for {
				select {
				case <-p.ctx.Done():
					return
				case <-time.After(2 * time.Second):
				}
				if p.probe() {
					return
				}
			}
		}()
	}
}

func (p *proxy) probe() bool {
	ctx, cancel := context.WithTimeout(p.ctx, 5*time.Second)
	defer cancel()
	c, err := p.open(ctx)
	if err == nil && p.kind == "socks5" {
		err = p.socksAuth(c)
	}
	if c != nil {
		c.Close()
	}
	if err != nil {
		p.status.set("down", err.Error())
		return false
	}
	p.status.set("up", "")
	return true
}

func (p *proxy) open(ctx context.Context) (net.Conn, error) {
	var dialer net.Dialer
	c, err := dialer.DialContext(ctx, "tcp", p.address)
	if err != nil {
		return nil, fmt.Errorf("connecting to the %s proxy: %w", p.kind, err)
	}
	if deadline, ok := ctx.Deadline(); ok {
		c.SetDeadline(deadline)
	}
	return c, nil
}

func (p *proxy) connect(ctx context.Context, host string, port uint16) (net.Conn, error) {
	c, err := p.open(ctx)
	if err != nil {
		if ctx.Err() == context.Canceled {
			return nil, err
		}
		return nil, proxyDown{err}
	}
	var conn net.Conn
	if p.kind == "socks5" {
		conn, err = p.socksConnect(c, host, port)
	} else {
		conn, err = p.httpConnect(c, host, port)
	}
	if err != nil {
		c.Close()
		return nil, err
	}
	c.SetDeadline(time.Time{})
	return conn, nil
}

func (p *proxy) socksAuth(c net.Conn) error {
	method := byte(0)
	if p.username != "" || p.password != "" {
		method = 2
	}
	if _, err := c.Write([]byte{5, 1, method}); err != nil {
		return fmt.Errorf("talking to the SOCKS5 proxy: %w", err)
	}
	var answer [2]byte
	if _, err := io.ReadFull(c, answer[:]); err != nil {
		return fmt.Errorf("talking to the SOCKS5 proxy: %w", err)
	}
	if answer[0] != 5 || answer[1] != method {
		return errors.New("the SOCKS5 proxy refused the authentication method")
	}
	if method == 0 {
		return nil
	}
	if len(p.username) > 255 || len(p.password) > 255 {
		return errors.New("the SOCKS5 username and password must be shorter than 256 bytes")
	}
	request := append([]byte{1, byte(len(p.username))}, p.username...)
	request = append(append(request, byte(len(p.password))), p.password...)
	_, err := c.Write(request)
	clear(request)
	if err != nil {
		return fmt.Errorf("talking to the SOCKS5 proxy: %w", err)
	}
	if _, err := io.ReadFull(c, answer[:]); err != nil {
		return fmt.Errorf("talking to the SOCKS5 proxy: %w", err)
	}
	if answer[1] != 0 {
		return errors.New("the SOCKS5 proxy refused the username and password")
	}
	return nil
}

func (p *proxy) socksConnect(c net.Conn, host string, port uint16) (net.Conn, error) {
	if err := p.socksAuth(c); err != nil {
		return nil, proxyDown{err}
	}
	request := []byte{5, 1, 0}
	if addr, err := netip.ParseAddr(host); err == nil && addr.Is4() {
		request = append(append(request, 1), addr.AsSlice()...)
	} else if err == nil {
		request = append(append(request, 4), addr.AsSlice()...)
	} else if len(host) <= 255 {
		request = append(append(request, 3, byte(len(host))), host...)
	} else {
		return nil, errors.New("the host name is too long for SOCKS5")
	}
	request = append(request, byte(port>>8), byte(port))
	if _, err := c.Write(request); err != nil {
		return nil, proxyDown{fmt.Errorf("talking to the SOCKS5 proxy: %w", err)}
	}
	var head [4]byte
	if _, err := io.ReadFull(c, head[:]); err != nil {
		return nil, fmt.Errorf("waiting for the SOCKS5 proxy to connect: %w", err)
	}
	if head[1] != 0 {
		return nil, fmt.Errorf("the SOCKS5 proxy could not connect to %s: reply %d", net.JoinHostPort(host, strconv.Itoa(int(port))), head[1])
	}
	var rest int
	switch head[3] {
	case 1:
		rest = 4 + 2
	case 4:
		rest = 16 + 2
	case 3:
		var size [1]byte
		if _, err := io.ReadFull(c, size[:]); err != nil {
			return nil, err
		}
		rest = int(size[0]) + 2
	default:
		return nil, errors.New("the SOCKS5 proxy sent an unknown address type")
	}
	if _, err := io.ReadFull(c, make([]byte, rest)); err != nil {
		return nil, err
	}
	return c, nil
}

type bufferedConn struct {
	net.Conn
	r *bufio.Reader
}

func (c *bufferedConn) Read(b []byte) (int, error) { return c.r.Read(b) }

func (c *bufferedConn) CloseWrite() error {
	if w, ok := c.Conn.(closeWriter); ok {
		return w.CloseWrite()
	}
	return c.Conn.Close()
}

func (p *proxy) httpConnect(c net.Conn, host string, port uint16) (net.Conn, error) {
	target := net.JoinHostPort(host, strconv.Itoa(int(port)))
	request := "CONNECT " + target + " HTTP/1.1\r\nHost: " + target + "\r\n"
	if p.username != "" || p.password != "" {
		request += "Proxy-Authorization: Basic " + base64.StdEncoding.EncodeToString([]byte(p.username+":"+p.password)) + "\r\n"
	}
	if _, err := io.WriteString(c, request+"\r\n"); err != nil {
		return nil, proxyDown{fmt.Errorf("talking to the HTTP proxy: %w", err)}
	}
	r := bufio.NewReader(c)
	response, err := http.ReadResponse(r, &http.Request{Method: http.MethodConnect})
	if err != nil {
		return nil, fmt.Errorf("waiting for the HTTP proxy to connect: %w", err)
	}
	if response.StatusCode == http.StatusProxyAuthRequired {
		return nil, proxyDown{errors.New("the HTTP proxy refused the credentials")}
	}
	if response.StatusCode/100 != 2 {
		return nil, fmt.Errorf("the HTTP proxy could not connect to %s: %s", target, response.Status)
	}
	if r.Buffered() > 0 {
		return &bufferedConn{Conn: c, r: r}, nil
	}
	return c, nil
}
