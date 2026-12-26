package main

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"sync"
	"time"

	"golang.org/x/sys/unix"
)

type config struct {
	Dialer dialerConfig `json:"dialer"`
	Socks  *socksConfig `json:"socks"`
}

type dialerConfig struct {
	Kind     string `json:"kind"`
	Address  string `json:"address"`
	Username string `json:"username"`
	Password string `json:"password"`
	Config   string `json:"config"`
	DNS      string `json:"dns"`
}

type status struct {
	mu     sync.Mutex
	out    *json.Encoder
	state  string
	reason string
}

func (s *status) emit(event map[string]any) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.out.Encode(event)
}

func (s *status) set(state, reason string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.state == state {
		return
	}
	s.state, s.reason = state, reason
	event := map[string]any{"event": "state", "state": state}
	if reason != "" {
		event["reason"] = reason
	}
	s.out.Encode(event)
}

type daemon struct {
	up       upstream
	status   *status
	mu       sync.Mutex
	sessions map[string]*session
	closed   bool
}

func serve(args []string) error {
	flags := flag.NewFlagSet("serve", flag.ContinueOnError)
	control := flags.String("control", "", "path of the control socket")
	if err := flags.Parse(args); err != nil {
		return err
	}
	if *control == "" {
		return errors.New("--control is required")
	}
	in := bufio.NewReader(os.Stdin)
	line, err := in.ReadBytes('\n')
	if err != nil {
		return fmt.Errorf("reading the configuration from stdin: %w", err)
	}
	var cfg config
	err = json.Unmarshal(line, &cfg)
	clear(line)
	if err != nil {
		return fmt.Errorf("parsing the configuration: %w", err)
	}
	st := &status{out: json.NewEncoder(os.Stdout)}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	up, err := newUpstream(ctx, cfg.Dialer, st)
	socksCfg := cfg.Socks
	cfg = config{}
	if err != nil {
		return err
	}
	defer up.close()
	listener, err := net.ListenUnix("unixpacket", &net.UnixAddr{Name: *control, Net: "unixpacket"})
	if err != nil {
		return err
	}
	d := &daemon{up: up, status: st, sessions: map[string]*session{}}
	ready := map[string]any{"event": "ready"}
	if socksCfg != nil {
		socks, err := newSocksServer(*socksCfg, up)
		if err != nil {
			return err
		}
		defer socks.listener.Close()
		go socks.serve(ctx)
		ready["socks"] = socks.listener.Addr().String()
	}
	st.emit(ready)
	go func() {
		io.Copy(io.Discard, in)
		listener.Close()
	}()
	for {
		c, err := listener.AcceptUnix()
		if err != nil {
			break
		}
		go d.accept(c)
	}
	d.closeAll()
	return nil
}

func reply(c *net.UnixConn, message map[string]any) {
	data, _ := json.Marshal(message)
	c.Write(data)
}

func (d *daemon) accept(c *net.UnixConn) {
	defer c.Close()
	c.SetDeadline(time.Now().Add(10 * time.Second))
	buf := make([]byte, 4096)
	oob := make([]byte, unix.CmsgSpace(4*4))
	n, _, _, _, err := c.ReadMsgUnix(buf, oob)
	if err != nil {
		return
	}
	var hello struct {
		ID  string `json:"id"`
		PID int    `json:"pid"`
	}
	if err := json.Unmarshal(buf[:n], &hello); err != nil || hello.ID == "" || hello.PID <= 0 {
		reply(c, map[string]any{"error": "expected an id and the pid of the holder"})
		return
	}
	pidfd, err := unix.PidfdOpen(hello.PID, 0)
	if err != nil {
		reply(c, map[string]any{"error": fmt.Sprintf("watching process %d: %v", hello.PID, err)})
		return
	}
	reply(c, map[string]any{"mtu": d.up.mtu()})
	n, oobn, _, _, err := c.ReadMsgUnix(buf, oob)
	fds := receivedFds(oob[:oobn])
	if err != nil || n == 0 || len(fds) != 1 {
		for _, fd := range fds {
			unix.Close(fd)
		}
		unix.Close(pidfd)
		reply(c, map[string]any{"error": "expected one TUN file descriptor"})
		return
	}
	if err := d.start(hello.ID, fds[0], pidfd); err != nil {
		unix.Close(fds[0])
		unix.Close(pidfd)
		reply(c, map[string]any{"error": err.Error()})
		return
	}
	reply(c, map[string]any{"ok": true})
}

func receivedFds(oob []byte) []int {
	messages, err := unix.ParseSocketControlMessage(oob)
	if err != nil {
		return nil
	}
	var fds []int
	for _, m := range messages {
		rights, err := unix.ParseUnixRights(&m)
		if err == nil {
			fds = append(fds, rights...)
		}
	}
	return fds
}

func checkTun(fd int) error {
	ifr, err := unix.NewIfreq("")
	if err != nil {
		return err
	}
	if err := unix.IoctlIfreq(fd, unix.TUNGETIFF, ifr); err != nil {
		return fmt.Errorf("the file descriptor is not a TUN device: %w", err)
	}
	if ifr.Uint16()&(unix.IFF_TUN|unix.IFF_TAP|unix.IFF_NO_PI) != unix.IFF_TUN|unix.IFF_NO_PI {
		return errors.New("the TUN device must be IFF_TUN with IFF_NO_PI")
	}
	return nil
}

func (d *daemon) start(id string, tun, pidfd int) error {
	if err := checkTun(tun); err != nil {
		return err
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.closed {
		return errors.New("the daemon is stopping")
	}
	if d.sessions[id] != nil {
		return fmt.Errorf("sandbox %s is attached already", id)
	}
	s, err := newSession(d, id, tun, pidfd)
	if err != nil {
		return err
	}
	d.sessions[id] = s
	d.status.emit(map[string]any{"event": "attached", "id": id})
	go func() {
		unix.Poll([]unix.PollFd{{Fd: int32(pidfd), Events: unix.POLLIN}}, -1)
		d.end(s)
	}()
	return nil
}

func (d *daemon) end(s *session) {
	s.once.Do(func() {
		go func() {
			s.close()
			d.mu.Lock()
			delete(d.sessions, s.id)
			d.mu.Unlock()
			d.status.emit(map[string]any{"event": "detached", "id": s.id})
		}()
	})
}

func (d *daemon) closeAll() {
	d.mu.Lock()
	d.closed = true
	sessions := make([]*session, 0, len(d.sessions))
	for _, s := range d.sessions {
		sessions = append(sessions, s)
	}
	d.mu.Unlock()
	for _, s := range sessions {
		s.close()
	}
}
