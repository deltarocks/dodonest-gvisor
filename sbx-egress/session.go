package main

import (
	"context"
	"fmt"
	"io"
	"net"
	"net/netip"
	"sync"
	"time"

	"golang.org/x/sys/unix"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/header"
	"gvisor.dev/gvisor/pkg/tcpip/link/fdbased"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/tcp"
	"gvisor.dev/gvisor/pkg/tcpip/transport/udp"
	"gvisor.dev/gvisor/pkg/waiter"
)

const nicID = 1

var virtualDNS = netip.MustParseAddrPort("10.0.2.3:53")

type session struct {
	d      *daemon
	id     string
	tun    int
	pidfd  int
	stack  *stack.Stack
	fake   *fakeDNS
	ctx    context.Context
	cancel context.CancelFunc
	once   sync.Once
	closed sync.Once
}

func newSession(d *daemon, id string, tun, pidfd int) (*session, error) {
	ctx, cancel := context.WithCancel(context.Background())
	s := &session{d: d, id: id, tun: tun, pidfd: pidfd, ctx: ctx, cancel: cancel}
	if d.up.fakeDNS() {
		s.fake = newFakeDNS()
	}
	link, err := fdbased.New(&fdbased.Options{
		FDs:               []int{tun},
		MTU:               uint32(d.up.mtu()),
		RXChecksumOffload: true,
		ClosedFunc:        func(tcpip.Error) { d.end(s) },
	})
	if err != nil {
		cancel()
		return nil, err
	}
	s.stack = stack.New(stack.Options{
		NetworkProtocols:   []stack.NetworkProtocolFactory{ipv4.NewProtocol},
		TransportProtocols: []stack.TransportProtocolFactory{tcp.NewProtocol, udp.NewProtocol},
	})
	sack := tcpip.TCPSACKEnabled(true)
	s.stack.SetTransportProtocolOption(tcp.ProtocolNumber, &sack)
	if err := s.stack.CreateNIC(nicID, link); err != nil {
		s.stack.Destroy()
		cancel()
		return nil, fmt.Errorf("creating the sandbox NIC: %v", err)
	}
	s.stack.SetPromiscuousMode(nicID, true)
	s.stack.SetSpoofing(nicID, true)
	s.stack.SetRouteTable([]tcpip.Route{{Destination: header.IPv4EmptySubnet, NIC: nicID}})
	s.stack.SetTransportProtocolHandler(tcp.ProtocolNumber, tcp.NewForwarder(s.stack, 0, 1024, s.tcp).HandlePacket)
	s.stack.SetTransportProtocolHandler(udp.ProtocolNumber, udp.NewForwarder(s.stack, s.udp).HandlePacket)
	return s, nil
}

func (s *session) close() {
	s.closed.Do(func() {
		s.cancel()
		s.stack.RemoveNIC(nicID)
		s.stack.Destroy()
		unix.Close(s.tun)
		unix.Close(s.pidfd)
	})
}

func addrPort(a tcpip.Address, port uint16) netip.AddrPort {
	addr, _ := netip.AddrFromSlice(a.AsSlice())
	return netip.AddrPortFrom(addr, port)
}

func (s *session) tcp(r *tcp.ForwarderRequest) {
	id := r.ID()
	dst := addrPort(id.LocalAddress, id.LocalPort)
	if dst == virtualDNS && s.fake != nil {
		var wq waiter.Queue
		ep, err := r.CreateEndpoint(&wq)
		if err != nil {
			r.Complete(true)
			return
		}
		r.Complete(false)
		conn := gonet.NewTCPConn(&wq, ep)
		stop := context.AfterFunc(s.ctx, func() { conn.Close() })
		defer stop()
		s.fake.serveTCP(conn)
		return
	}
	host, port, ok := s.target(dst)
	if !ok {
		r.Complete(true)
		return
	}
	ctx, cancel := context.WithTimeout(s.ctx, 30*time.Second)
	up, err := s.d.up.dialTCP(ctx, host, port)
	cancel()
	if err != nil {
		r.Complete(true)
		return
	}
	var wq waiter.Queue
	ep, terr := r.CreateEndpoint(&wq)
	if terr != nil {
		r.Complete(true)
		up.Close()
		return
	}
	r.Complete(false)
	relay(s.ctx, gonet.NewTCPConn(&wq, ep), up)
}

func (s *session) target(dst netip.AddrPort) (string, uint16, bool) {
	if dst == virtualDNS {
		resolver, ok := s.d.up.resolver()
		if !ok {
			return "", 0, false
		}
		return resolver.Addr().String(), resolver.Port(), true
	}
	if s.fake != nil && fakePrefix.Contains(dst.Addr()) {
		name, ok := s.fake.name(dst.Addr())
		return name, dst.Port(), ok
	}
	return dst.Addr().String(), dst.Port(), true
}

func (s *session) udp(r *udp.ForwarderRequest) {
	id := r.ID()
	dst := addrPort(id.LocalAddress, id.LocalPort)
	if s.fake != nil {
		if dst.Port() != 53 {
			return
		}
		var wq waiter.Queue
		ep, err := r.CreateEndpoint(&wq)
		if err != nil {
			return
		}
		go s.fake.serveUDP(s.ctx, gonet.NewUDPConn(&wq, ep))
		return
	}
	if dst == virtualDNS {
		resolver, ok := s.d.up.resolver()
		if !ok {
			return
		}
		dst = resolver
	}
	var wq waiter.Queue
	ep, err := r.CreateEndpoint(&wq)
	if err != nil {
		return
	}
	conn := gonet.NewUDPConn(&wq, ep)
	go func() {
		ctx, cancel := context.WithTimeout(s.ctx, 10*time.Second)
		up, err := s.d.up.dialUDP(ctx, dst)
		cancel()
		if err != nil {
			conn.Close()
			return
		}
		relayUDP(s.ctx, conn, up, 60*time.Second)
	}()
}

type closeWriter interface {
	CloseWrite() error
}

func relay(ctx context.Context, a, b net.Conn) {
	stop := context.AfterFunc(ctx, func() {
		a.Close()
		b.Close()
	})
	defer stop()
	var wg sync.WaitGroup
	pipe := func(dst, src net.Conn) {
		defer wg.Done()
		if _, err := io.Copy(dst, src); err != nil {
			a.Close()
			b.Close()
			return
		}
		if w, ok := dst.(closeWriter); ok {
			w.CloseWrite()
		} else {
			dst.Close()
		}
	}
	wg.Add(2)
	go pipe(a, b)
	go pipe(b, a)
	wg.Wait()
	a.Close()
	b.Close()
}

func relayUDP(ctx context.Context, a, b net.Conn, idle time.Duration) {
	stop := context.AfterFunc(ctx, func() {
		a.Close()
		b.Close()
	})
	defer stop()
	var wg sync.WaitGroup
	pipe := func(dst, src net.Conn) {
		defer wg.Done()
		defer a.Close()
		defer b.Close()
		buf := make([]byte, 65535)
		for {
			src.SetReadDeadline(time.Now().Add(idle))
			n, err := src.Read(buf)
			if err != nil {
				return
			}
			if _, err := dst.Write(buf[:n]); err != nil {
				return
			}
		}
	}
	wg.Add(2)
	go pipe(a, b)
	go pipe(b, a)
	wg.Wait()
}
