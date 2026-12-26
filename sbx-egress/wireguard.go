package main

import (
	"bufio"
	"context"
	"encoding/base64"
	"encoding/hex"
	"errors"
	"fmt"
	"net"
	"net/netip"
	"os"
	"strconv"
	"strings"
	"sync"
	"time"

	"golang.zx2c4.com/wireguard/conn"
	"golang.zx2c4.com/wireguard/device"
	"golang.zx2c4.com/wireguard/tun/netstack"
)

const defaultKeepalive = 25

type wgConfig struct {
	addresses []netip.Addr
	dns       []netip.Addr
	mtu       int
	uapi      string
	endpoints []string
}

func wgKey(value string) (string, error) {
	key, err := base64.StdEncoding.DecodeString(strings.TrimSpace(value))
	if err != nil || len(key) != 32 {
		return "", errors.New("a key must be 32 bytes in base64")
	}
	return hex.EncodeToString(key), nil
}

func parseWgQuick(text string) (*wgConfig, error) {
	cfg := &wgConfig{mtu: 1420}
	var iface strings.Builder
	type peerLines struct {
		publicKey string
		lines     strings.Builder
		keepalive bool
	}
	var peers []*peerLines
	section := ""
	scanner := bufio.NewScanner(strings.NewReader(text))
	number := 0
	for scanner.Scan() {
		number++
		fail := func(err error) (*wgConfig, error) {
			return nil, fmt.Errorf("line %d: %w", number, err)
		}
		line := strings.TrimSpace(scanner.Text())
		if i := strings.IndexByte(line, '#'); i >= 0 {
			line = strings.TrimSpace(line[:i])
		}
		if line == "" {
			continue
		}
		if strings.HasPrefix(line, "[") {
			section = strings.ToLower(strings.Trim(line, "[]"))
			if section == "peer" {
				peers = append(peers, &peerLines{})
			} else if section != "interface" {
				return fail(errors.New("unknown section"))
			}
			continue
		}
		key, value, ok := strings.Cut(line, "=")
		if !ok {
			return fail(errors.New("expected key = value"))
		}
		key, value = strings.ToLower(strings.TrimSpace(key)), strings.TrimSpace(value)
		var current *peerLines
		if section == "peer" {
			current = peers[len(peers)-1]
		}
		switch section + "." + key {
		case "interface.privatekey":
			hexKey, err := wgKey(value)
			if err != nil {
				return fail(fmt.Errorf("PrivateKey: %w", err))
			}
			fmt.Fprintf(&iface, "private_key=%s\n", hexKey)
		case "interface.listenport":
			fmt.Fprintf(&iface, "listen_port=%s\n", value)
		case "interface.address":
			for _, item := range strings.Split(value, ",") {
				prefix, err := netip.ParsePrefix(strings.TrimSpace(item))
				if err != nil {
					return fail(fmt.Errorf("Address: %w", err))
				}
				cfg.addresses = append(cfg.addresses, prefix.Addr())
			}
		case "interface.dns":
			for _, item := range strings.Split(value, ",") {
				addr, err := netip.ParseAddr(strings.TrimSpace(item))
				if err != nil {
					return fail(fmt.Errorf("DNS: only addresses are supported: %w", err))
				}
				cfg.dns = append(cfg.dns, addr)
			}
		case "interface.mtu":
			mtu, err := strconv.Atoi(value)
			if err != nil || mtu < 576 || mtu > 65535 {
				return fail(errors.New("MTU must be between 576 and 65535"))
			}
			cfg.mtu = mtu
		case "interface.table", "interface.preup", "interface.postup", "interface.predown", "interface.postdown", "interface.saveconfig", "interface.fwmark":
		case "peer.publickey":
			hexKey, err := wgKey(value)
			if err != nil {
				return fail(fmt.Errorf("PublicKey: %w", err))
			}
			current.publicKey = hexKey
		case "peer.presharedkey":
			hexKey, err := wgKey(value)
			if err != nil {
				return fail(fmt.Errorf("PresharedKey: %w", err))
			}
			fmt.Fprintf(&current.lines, "preshared_key=%s\n", hexKey)
		case "peer.endpoint":
			addr, err := net.ResolveUDPAddr("udp", value)
			if err != nil {
				return fail(fmt.Errorf("Endpoint: %w", err))
			}
			endpoint := netip.AddrPortFrom(addr.AddrPort().Addr().Unmap(), addr.AddrPort().Port())
			fmt.Fprintf(&current.lines, "endpoint=%s\n", endpoint)
			cfg.endpoints = append(cfg.endpoints, endpoint.String())
		case "peer.allowedips":
			for _, item := range strings.Split(value, ",") {
				prefix, err := netip.ParsePrefix(strings.TrimSpace(item))
				if err != nil {
					return fail(fmt.Errorf("AllowedIPs: %w", err))
				}
				fmt.Fprintf(&current.lines, "allowed_ip=%s\n", prefix.Masked())
			}
		case "peer.persistentkeepalive":
			if value == "off" {
				value = "0"
			}
			if _, err := strconv.ParseUint(value, 10, 16); err != nil {
				return fail(errors.New("PersistentKeepalive must be a number of seconds"))
			}
			fmt.Fprintf(&current.lines, "persistent_keepalive_interval=%s\n", value)
			current.keepalive = true
		default:
			return fail(errors.New("unsupported setting"))
		}
	}
	if err := scanner.Err(); err != nil {
		return nil, err
	}
	if len(cfg.addresses) == 0 {
		return nil, errors.New("the configuration needs an Address")
	}
	if len(peers) == 0 {
		return nil, errors.New("the configuration needs a [Peer]")
	}
	iface.WriteString("replace_peers=true\n")
	for _, peer := range peers {
		if peer.publicKey == "" {
			return nil, errors.New("every [Peer] needs a PublicKey")
		}
		fmt.Fprintf(&iface, "public_key=%s\nreplace_allowed_ips=true\n%s", peer.publicKey, peer.lines.String())
		if !peer.keepalive {
			fmt.Fprintf(&iface, "persistent_keepalive_interval=%d\n", defaultKeepalive)
		}
	}
	cfg.uapi = iface.String()
	return cfg, nil
}

type watchedBind struct {
	conn.Bind
	health *wgHealth
}

func (b *watchedBind) Send(bufs [][]byte, ep conn.Endpoint) error {
	for _, buf := range bufs {
		if len(buf) > 0 && buf[0] == device.MessageInitiationType {
			b.health.initiated()
		}
	}
	return b.Bind.Send(bufs, ep)
}

type wgHealth struct {
	mu      sync.Mutex
	pending time.Time
}

func (h *wgHealth) initiated() {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.pending.IsZero() {
		h.pending = time.Now()
	}
}

type wireguard struct {
	dev     *device.Device
	tnet    *netstack.Net
	cfg     *wgConfig
	health  *wgHealth
	status  *status
	stopped chan struct{}
}

func newWgDevice(text string, bind conn.Bind) (*device.Device, *netstack.Net, *wgConfig, error) {
	cfg, err := parseWgQuick(text)
	if err != nil {
		return nil, nil, nil, fmt.Errorf("the WireGuard configuration: %w", err)
	}
	tunDev, tnet, err := netstack.CreateNetTUN(cfg.addresses, cfg.dns, cfg.mtu)
	if err != nil {
		return nil, nil, nil, err
	}
	logger := &device.Logger{
		Verbosef: device.DiscardLogf,
		Errorf:   func(format string, args ...any) { fmt.Fprintf(os.Stderr, "wireguard: "+format+"\n", args...) },
	}
	dev := device.NewDevice(tunDev, bind, logger)
	err = dev.IpcSet(cfg.uapi)
	cfg.uapi = ""
	if err != nil {
		dev.Close()
		return nil, nil, nil, fmt.Errorf("the WireGuard configuration: %w", err)
	}
	if err := dev.Up(); err != nil {
		dev.Close()
		return nil, nil, nil, err
	}
	return dev, tnet, cfg, nil
}

func newWireguard(ctx context.Context, text string, st *status) (*wireguard, error) {
	health := &wgHealth{}
	dev, tnet, cfg, err := newWgDevice(text, &watchedBind{Bind: conn.NewDefaultBind(), health: health})
	if err != nil {
		return nil, err
	}
	w := &wireguard{dev: dev, tnet: tnet, cfg: cfg, health: health, status: st, stopped: make(chan struct{})}
	go w.watch(ctx)
	return w, nil
}

func (w *wireguard) handshakes() (time.Time, uint64) {
	text, err := w.dev.IpcGet()
	if err != nil {
		return time.Time{}, 0
	}
	var latest time.Time
	var sec int64
	var rx uint64
	for line := range strings.Lines(text) {
		key, value, _ := strings.Cut(strings.TrimSpace(line), "=")
		switch key {
		case "last_handshake_time_sec":
			sec, _ = strconv.ParseInt(value, 10, 64)
		case "last_handshake_time_nsec":
			nsec, _ := strconv.ParseInt(value, 10, 64)
			if sec != 0 || nsec != 0 {
				if t := time.Unix(sec, nsec); t.After(latest) {
					latest = t
				}
			}
		case "rx_bytes":
			n, _ := strconv.ParseUint(value, 10, 64)
			rx += n
		}
	}
	return latest, rx
}

func (w *wireguard) watch(ctx context.Context) {
	ticker := time.NewTicker(250 * time.Millisecond)
	defer ticker.Stop()
	var lastRx uint64
	for {
		select {
		case <-ctx.Done():
			return
		case <-w.stopped:
			return
		case <-ticker.C:
		}
		handshake, rx := w.handshakes()
		w.health.mu.Lock()
		pending := w.health.pending
		if !pending.IsZero() && !handshake.Before(pending) {
			w.health.pending = time.Time{}
			pending = time.Time{}
		}
		w.health.mu.Unlock()
		switch {
		case !pending.IsZero() && time.Since(pending) > device.RekeyTimeout+time.Second:
			w.status.set("down", fmt.Sprintf("no handshake with %s for %s", strings.Join(w.cfg.endpoints, ", "), time.Since(pending).Round(time.Second)))
		case pending.IsZero() && !handshake.IsZero() && time.Since(handshake) < device.RejectAfterTime:
			w.status.set("up", "")
		case rx > lastRx && pending.IsZero():
			w.status.set("up", "")
		}
		lastRx = rx
	}
}

func (w *wireguard) mtu() int      { return w.cfg.mtu }
func (w *wireguard) fakeDNS() bool { return false }

func (w *wireguard) close() {
	close(w.stopped)
	w.dev.Close()
}

func (w *wireguard) resolver() (netip.AddrPort, bool) {
	for _, addr := range w.cfg.dns {
		if addr.Is4() {
			return netip.AddrPortFrom(addr, 53), true
		}
	}
	return netip.AddrPort{}, false
}

func (w *wireguard) dialTCP(ctx context.Context, host string, port uint16) (net.Conn, error) {
	addr, err := netip.ParseAddr(host)
	if err != nil {
		return w.tnet.DialContext(ctx, "tcp", net.JoinHostPort(host, strconv.Itoa(int(port))))
	}
	return w.tnet.DialContextTCPAddrPort(ctx, netip.AddrPortFrom(addr, port))
}

func (w *wireguard) dialUDP(_ context.Context, dst netip.AddrPort) (net.Conn, error) {
	return w.tnet.DialUDPAddrPort(netip.AddrPort{}, dst)
}
