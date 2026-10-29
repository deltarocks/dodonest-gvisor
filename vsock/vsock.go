package vsock

import (
	"fmt"
	"sync"

	"gvisor.dev/gvisor/pkg/abi/linux"
	"gvisor.dev/gvisor/pkg/abi/linux/errno"
	"gvisor.dev/gvisor/pkg/context"
	"gvisor.dev/gvisor/pkg/hostarch"
	"gvisor.dev/gvisor/pkg/marshal"
	"gvisor.dev/gvisor/pkg/marshal/primitive"
	"gvisor.dev/gvisor/pkg/sentry/fsimpl/sockfs"
	"gvisor.dev/gvisor/pkg/sentry/kernel"
	ktime "gvisor.dev/gvisor/pkg/sentry/ktime"
	"gvisor.dev/gvisor/pkg/sentry/socket"
	"gvisor.dev/gvisor/pkg/sentry/socket/unix"
	"gvisor.dev/gvisor/pkg/sentry/socket/unix/transport"
	"gvisor.dev/gvisor/pkg/sentry/vfs"
	"gvisor.dev/gvisor/pkg/syserr"
	"gvisor.dev/gvisor/pkg/usermem"
	"gvisor.dev/gvisor/pkg/waiter"
)

const (
	Dir = "/run/vsock"

	CIDAny   = 0xffffffff
	CIDLocal = 1
	CIDHost  = 2
	CIDGuest = 3
	PortAny  = 0xffffffff

	sockaddrSize   = 16
	firstEphemeral = 1024
	bindAttempts   = 64
)

type addr struct {
	cid  uint32
	port uint32
}

func (a addr) path() string {
	return fmt.Sprintf("%s/%d/%d", Dir, a.cid, a.port)
}

func (a addr) sockaddr() (linux.SockAddr, uint32) {
	var out linux.SockAddrInet6
	out.Family = linux.AF_VSOCK
	out.Flowinfo = a.port
	hostarch.ByteOrder.PutUint32(out.Addr[0:4], a.cid)
	return &out, sockaddrSize
}

func parse(b []byte) (addr, *syserr.Error) {
	if len(b) < sockaddrSize {
		return addr{}, syserr.ErrInvalidArgument
	}
	if hostarch.ByteOrder.Uint16(b) != linux.AF_VSOCK {
		return addr{}, syserr.ErrAddressFamilyNotSupported
	}
	return addr{
		port: hostarch.ByteOrder.Uint32(b[4:8]),
		cid:  hostarch.ByteOrder.Uint32(b[8:12]),
	}, nil
}

func unixSockaddr(path string) []byte {
	b := make([]byte, 2+len(path))
	hostarch.ByteOrder.PutUint16(b, linux.AF_UNIX)
	copy(b[2:], path)
	return b
}

var ephemeral struct {
	sync.Mutex
	next uint32
}

func nextPort() uint32 {
	ephemeral.Lock()
	defer ephemeral.Unlock()
	if ephemeral.next < firstEphemeral || ephemeral.next == PortAny {
		ephemeral.next = firstEphemeral
	}
	port := ephemeral.next
	ephemeral.next++
	return port
}

type Socket struct {
	*unix.Socket

	vfsfd vfs.FileDescription
	inner *vfs.FileDescription
	stype linux.SockType

	mu        sync.Mutex
	local     addr
	hasLocal  bool
	bound     bool
	peer      addr
	connected bool
}

var _ socket.Socket = (*Socket)(nil)

func newFile(t *kernel.Task, ep transport.Endpoint, stype linux.SockType) (*Socket, *vfs.FileDescription, *syserr.Error) {
	inner, err := unix.NewSockfsFile(t, ep, stype)
	if err != nil {
		ep.Close(t)
		return nil, nil, err
	}
	s := &Socket{Socket: inner.Impl().(*unix.Socket), inner: inner, stype: stype}
	mnt := t.Kernel().SocketMount()
	d := sockfs.NewDentry(t, mnt)
	defer d.DecRef(t)
	if e := s.vfsfd.Init(s, linux.O_RDWR, t.Credentials(), mnt, d, &vfs.FileDescriptionOptions{
		DenyPRead:         true,
		DenyPWrite:        true,
		UseDentryMetadata: true,
		SpecialFile:       true,
	}); e != nil {
		inner.DecRef(t)
		return nil, nil, syserr.FromError(e)
	}
	return s, &s.vfsfd, nil
}

func (s *Socket) Release(ctx context.Context) {
	kernel.KernelFromContext(ctx).DeleteSocket(&s.vfsfd)
	s.inner.DecRef(ctx)
}

func (s *Socket) Type() (int, linux.SockType, int) {
	return linux.AF_VSOCK, s.stype, 0
}

func (s *Socket) GetSockOpt(t *kernel.Task, level, name int, outPtr hostarch.Addr, outLen int) (marshal.Marshallable, *syserr.Error) {
	if level == linux.SOL_SOCKET && name == linux.SO_DOMAIN {
		if outLen < 4 {
			return nil, syserr.ErrInvalidArgument
		}
		v := primitive.Int32(linux.AF_VSOCK)
		return &v, nil
	}
	return s.Socket.GetSockOpt(t, level, name, outPtr, outLen)
}

func (s *Socket) Bind(t *kernel.Task, sockaddr []byte) *syserr.Error {
	a, err := parse(sockaddr)
	if err != nil {
		return err
	}
	switch a.cid {
	case CIDAny, CIDLocal, CIDGuest:
		a.cid = CIDGuest
	default:
		return syserr.ErrAddressNotAvailable
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.bound || s.connected {
		return syserr.ErrInvalidArgument
	}
	if a.port == PortAny {
		for i := 0; i < bindAttempts; i++ {
			a.port = nextPort()
			if err = s.Socket.Bind(t, unixSockaddr(a.path())); err != syserr.ErrAddressInUse {
				break
			}
		}
	} else {
		err = s.Socket.Bind(t, unixSockaddr(a.path()))
	}
	if err != nil {
		return err
	}
	s.local, s.hasLocal, s.bound = a, true, true
	return nil
}

func (s *Socket) Connect(t *kernel.Task, sockaddr []byte, blocking bool) *syserr.Error {
	a, err := parse(sockaddr)
	if err != nil {
		return err
	}
	switch a.cid {
	case CIDAny:
		a.cid = CIDHost
	case CIDLocal:
		a.cid = CIDGuest
	}
	if a.port == PortAny {
		return syserr.ErrInvalidArgument
	}
	if err := s.Socket.Connect(t, unixSockaddr(a.path()), blocking); err != nil {
		if err.ToLinux() == errno.ENOENT {
			return syserr.ErrConnectionReset
		}
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.peer, s.connected = a, true
	if !s.hasLocal {
		s.local, s.hasLocal = addr{cid: CIDGuest, port: nextPort()}, true
	}
	return nil
}

func (s *Socket) blockingAccept(t *kernel.Task) (transport.Endpoint, *syserr.Error) {
	e, ch := waiter.NewChannelEntry(waiter.ReadableEvents)
	if err := s.EventRegister(&e); err != nil {
		return nil, syserr.FromError(err)
	}
	defer s.EventUnregister(&e)
	for {
		if ep, err := s.Endpoint().Accept(t, nil); err != syserr.ErrWouldBlock {
			return ep, err
		}
		if err := t.Block(ch); err != nil {
			return nil, syserr.FromError(err)
		}
	}
}

func (s *Socket) Accept(t *kernel.Task, peerRequested bool, flags int, blocking bool) (int32, linux.SockAddr, uint32, *syserr.Error) {
	ep, err := s.Endpoint().Accept(t, nil)
	if err == syserr.ErrWouldBlock && blocking {
		ep, err = s.blockingAccept(t)
	}
	if err != nil {
		return 0, nil, 0, err
	}
	child, fd, err := newFile(t, ep, s.stype)
	if err != nil {
		return 0, nil, 0, err
	}
	defer fd.DecRef(t)
	s.mu.Lock()
	child.local, child.hasLocal, child.bound = s.local, true, true
	s.mu.Unlock()
	child.peer, child.connected = addr{cid: CIDHost, port: nextPort()}, true
	if flags&linux.SOCK_NONBLOCK != 0 {
		if e := fd.SetStatusFlags(t, t.Credentials(), linux.SOCK_NONBLOCK); e != nil {
			return 0, nil, 0, syserr.FromError(e)
		}
	}
	nfd, e := t.NewFDFrom(0, fd, kernel.FDFlags{CloseOnExec: flags&linux.SOCK_CLOEXEC != 0})
	if e != nil {
		return 0, nil, 0, syserr.FromError(e)
	}
	t.Kernel().RecordSocket(fd)
	if !peerRequested {
		return nfd, nil, 0, nil
	}
	sa, l := child.peer.sockaddr()
	return nfd, sa, l, nil
}

func (s *Socket) GetSockName(t *kernel.Task) (linux.SockAddr, uint32, *syserr.Error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if !s.hasLocal {
		sa, l := addr{cid: CIDAny, port: PortAny}.sockaddr()
		return sa, l, nil
	}
	sa, l := s.local.sockaddr()
	return sa, l, nil
}

func (s *Socket) GetPeerName(t *kernel.Task) (linux.SockAddr, uint32, *syserr.Error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if !s.connected {
		return nil, 0, syserr.ErrNotConnected
	}
	sa, l := s.peer.sockaddr()
	return sa, l, nil
}

func (s *Socket) RecvMsg(t *kernel.Task, dst usermem.IOSequence, flags int, haveDeadline bool, deadline ktime.Time, senderRequested bool, controlDataLen uint64) (int, int, linux.SockAddr, uint32, socket.ControlMessages, *syserr.Error) {
	n, msgFlags, _, _, cms, err := s.Socket.RecvMsg(t, dst, flags, haveDeadline, deadline, false, controlDataLen)
	return n, msgFlags, nil, 0, cms, err
}

type provider struct{}

func (*provider) Socket(t *kernel.Task, stype linux.SockType, protocol int) (*vfs.FileDescription, *syserr.Error) {
	if protocol != 0 {
		return nil, syserr.ErrProtocolNotSupported
	}
	switch stype {
	case linux.SOCK_STREAM, linux.SOCK_SEQPACKET:
	default:
		return nil, syserr.ErrSocketNotSupported
	}
	_, fd, err := newFile(t, transport.NewConnectioned(t, stype, t.Kernel()), stype)
	return fd, err
}

func (*provider) Pair(*kernel.Task, linux.SockType, int) (*vfs.FileDescription, *vfs.FileDescription, *syserr.Error) {
	return nil, nil, syserr.ErrNotSupported
}

func init() {
	socket.RegisterProvider(linux.AF_VSOCK, &provider{})
}
