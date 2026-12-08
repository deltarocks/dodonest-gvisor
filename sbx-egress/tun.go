package main

import (
	"encoding/binary"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"net"
	"net/netip"
	"os"
	"os/exec"
	"strconv"
	"syscall"
	"time"

	"golang.org/x/sys/unix"
)

const tunName = "tun0"

var sandboxAddr = netip.MustParseAddr("10.0.2.15")

func attach(args []string) error {
	flags := flag.NewFlagSet("attach", flag.ContinueOnError)
	control := flags.String("control", "", "path of the daemon's control socket")
	id := flags.String("id", "", "name of the sandbox")
	if err := flags.Parse(args); err != nil {
		return err
	}
	rest := flags.Args()
	if *control == "" || *id == "" || len(rest) == 0 {
		return errors.New("usage: attach --control PATH --id NAME [COMMAND...] PID")
	}
	pid := rest[len(rest)-1]
	if n, err := strconv.Atoi(pid); err != nil || n <= 0 {
		return fmt.Errorf("expected the holder pid last, got %q", pid)
	}
	if before := rest[:len(rest)-1]; len(before) > 0 {
		cmd := exec.Command(before[0], append(before[1:], pid)...)
		cmd.Stdout, cmd.Stderr = os.Stderr, os.Stderr
		if err := cmd.Run(); err != nil {
			return fmt.Errorf("running %s: %w", before[0], err)
		}
	}
	self, err := os.Executable()
	if err != nil {
		return err
	}
	sbxRun, err := exec.LookPath("sbx-run")
	if err != nil {
		return err
	}
	cmd := exec.Command(sbxRun, "enter", "--target", pid, "--user", "--net", "--", self, "tun", "--control", *control, "--id", *id, "--pid", pid)
	cmd.Stdout, cmd.Stderr = os.Stderr, os.Stderr
	return cmd.Run()
}

func tunMain(args []string) error {
	flags := flag.NewFlagSet("tun", flag.ContinueOnError)
	control := flags.String("control", "", "path of the daemon's control socket")
	id := flags.String("id", "", "name of the sandbox")
	pid := flags.Int("pid", 0, "pid of the namespace holder")
	if err := flags.Parse(args); err != nil {
		return err
	}
	c, err := net.DialUnix("unixpacket", nil, &net.UnixAddr{Name: *control, Net: "unixpacket"})
	if err != nil {
		return fmt.Errorf("connecting to the egress daemon: %w", err)
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(10 * time.Second))
	hello, _ := json.Marshal(map[string]any{"id": *id, "pid": *pid})
	if _, err := c.Write(hello); err != nil {
		return err
	}
	var answer struct {
		MTU   int    `json:"mtu"`
		OK    bool   `json:"ok"`
		Error string `json:"error"`
	}
	read := func() error {
		buf := make([]byte, 4096)
		n, err := c.Read(buf)
		if err != nil {
			return fmt.Errorf("reading from the egress daemon: %w", err)
		}
		answer.Error = ""
		if err := json.Unmarshal(buf[:n], &answer); err != nil {
			return err
		}
		if answer.Error != "" {
			return errors.New(answer.Error)
		}
		return nil
	}
	if err := read(); err != nil {
		return err
	}
	fd, err := createTun(answer.MTU)
	if err != nil {
		return err
	}
	defer unix.Close(fd)
	if _, _, err := c.WriteMsgUnix([]byte("tun"), unix.UnixRights(fd), nil); err != nil {
		return err
	}
	if err := read(); err != nil {
		return err
	}
	if !answer.OK {
		return errors.New("the egress daemon did not take the TUN device")
	}
	return nil
}

func createTun(mtu int) (int, error) {
	fd, err := unix.Open("/dev/net/tun", unix.O_RDWR|unix.O_CLOEXEC, 0)
	if err != nil {
		return -1, fmt.Errorf("opening /dev/net/tun: %w", err)
	}
	if err := configureTun(fd, mtu); err != nil {
		unix.Close(fd)
		return -1, err
	}
	return fd, nil
}

func configureTun(fd, mtu int) error {
	ifr, err := unix.NewIfreq(tunName)
	if err != nil {
		return err
	}
	ifr.SetUint16(unix.IFF_TUN | unix.IFF_NO_PI)
	if err := unix.IoctlIfreq(fd, unix.TUNSETIFF, ifr); err != nil {
		return fmt.Errorf("creating %s: %w", tunName, err)
	}
	sock, err := unix.Socket(unix.AF_INET, unix.SOCK_DGRAM|unix.SOCK_CLOEXEC, 0)
	if err != nil {
		return err
	}
	defer unix.Close(sock)
	if err := linkUp(sock, "lo"); err != nil {
		return err
	}
	steps := []struct {
		what    string
		request uint
		set     func(*unix.Ifreq) error
	}{
		{"setting the MTU", unix.SIOCSIFMTU, func(r *unix.Ifreq) error { r.SetUint32(uint32(mtu)); return nil }},
		{"setting the address", unix.SIOCSIFADDR, func(r *unix.Ifreq) error { return r.SetInet4Addr(sandboxAddr.AsSlice()) }},
		{"setting the netmask", unix.SIOCSIFNETMASK, func(r *unix.Ifreq) error { return r.SetInet4Addr([]byte{255, 255, 255, 255}) }},
	}
	for _, step := range steps {
		r, _ := unix.NewIfreq(tunName)
		if err := step.set(r); err != nil {
			return err
		}
		if err := unix.IoctlIfreq(sock, step.request, r); err != nil {
			return fmt.Errorf("%s of %s: %w", step.what, tunName, err)
		}
	}
	if err := linkUp(sock, tunName); err != nil {
		return err
	}
	r, _ := unix.NewIfreq(tunName)
	if err := unix.IoctlIfreq(sock, unix.SIOCGIFINDEX, r); err != nil {
		return err
	}
	return defaultRoute(r.Uint32())
}

func linkUp(sock int, name string) error {
	r, err := unix.NewIfreq(name)
	if err != nil {
		return err
	}
	if err := unix.IoctlIfreq(sock, unix.SIOCGIFFLAGS, r); err != nil {
		return fmt.Errorf("reading the flags of %s: %w", name, err)
	}
	r.SetUint16(r.Uint16() | unix.IFF_UP)
	if err := unix.IoctlIfreq(sock, unix.SIOCSIFFLAGS, r); err != nil {
		return fmt.Errorf("bringing %s up: %w", name, err)
	}
	return nil
}

func defaultRoute(index uint32) error {
	fd, err := unix.Socket(unix.AF_NETLINK, unix.SOCK_RAW|unix.SOCK_CLOEXEC, unix.NETLINK_ROUTE)
	if err != nil {
		return err
	}
	defer unix.Close(fd)
	if err := unix.Bind(fd, &unix.SockaddrNetlink{Family: unix.AF_NETLINK}); err != nil {
		return err
	}
	msg := binary.NativeEndian.AppendUint32(nil, unix.SizeofNlMsghdr+unix.SizeofRtMsg+8)
	msg = binary.NativeEndian.AppendUint16(msg, unix.RTM_NEWROUTE)
	msg = binary.NativeEndian.AppendUint16(msg, unix.NLM_F_REQUEST|unix.NLM_F_ACK|unix.NLM_F_CREATE|unix.NLM_F_EXCL)
	msg = binary.NativeEndian.AppendUint32(msg, 1)
	msg = binary.NativeEndian.AppendUint32(msg, 0)
	msg = append(msg, unix.AF_INET, 0, 0, 0, unix.RT_TABLE_MAIN, unix.RTPROT_BOOT, unix.RT_SCOPE_LINK, unix.RTN_UNICAST)
	msg = binary.NativeEndian.AppendUint32(msg, 0)
	msg = binary.NativeEndian.AppendUint16(msg, 8)
	msg = binary.NativeEndian.AppendUint16(msg, unix.RTA_OIF)
	msg = binary.NativeEndian.AppendUint32(msg, index)
	if err := unix.Sendto(fd, msg, 0, &unix.SockaddrNetlink{Family: unix.AF_NETLINK}); err != nil {
		return err
	}
	buf := make([]byte, 4096)
	n, _, err := unix.Recvfrom(fd, buf, 0)
	if err != nil {
		return err
	}
	messages, err := syscall.ParseNetlinkMessage(buf[:n])
	if err != nil {
		return err
	}
	for _, m := range messages {
		if m.Header.Type == unix.NLMSG_ERROR && len(m.Data) >= 4 {
			if code := int32(binary.NativeEndian.Uint32(m.Data)); code != 0 {
				return fmt.Errorf("adding the default route: %w", syscall.Errno(-code))
			}
			return nil
		}
	}
	return errors.New("adding the default route: no answer from the kernel")
}
