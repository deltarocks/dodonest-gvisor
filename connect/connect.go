package connect

import (
	"context"
	"io"
	"os"
	"strconv"

	"github.com/google/subcommands"
	"golang.org/x/sys/unix"
	"gvisor.dev/gvisor/pkg/urpc"
	"gvisor.dev/gvisor/runsc/boot/sentryapi"
	"gvisor.dev/gvisor/runsc/cmd/util"
	"gvisor.dev/gvisor/runsc/config"
	"gvisor.dev/gvisor/runsc/container"
	"gvisor.dev/gvisor/runsc/flag"
)

type Command struct{}

func (*Command) Name() string {
	return "connect"
}

func (*Command) Synopsis() string {
	return "connect stdin and stdout to a TCP port on the loopback of a container"
}

func (*Command) Usage() string {
	return `connect <container-id> <port>

Connects to 127.0.0.1:<port> in the network stack of the container, with any
network type, and relays stdin to the connection and the connection to stdout.
When stdin ends, the writing side of the connection is shut down. The command
exits once the connection is closed.
`
}

func (*Command) SetFlags(*flag.FlagSet) {}

func (*Command) Execute(_ context.Context, f *flag.FlagSet, args ...any) subcommands.ExitStatus {
	if f.NArg() != 2 {
		f.Usage()
		return subcommands.ExitUsageError
	}
	conf := args[0].(*config.Config)
	port, err := strconv.ParseUint(f.Arg(1), 10, 16)
	if err != nil || port == 0 {
		util.Fatalf("invalid port %q", f.Arg(1))
	}
	c, err := container.Load(conf.RootDir, container.FullID{ContainerID: f.Arg(0)}, container.LoadOpts{})
	if err != nil {
		util.Fatalf("loading container: %v", err)
	}
	pair, err := unix.Socketpair(unix.AF_UNIX, unix.SOCK_STREAM|unix.SOCK_CLOEXEC, 0)
	if err != nil {
		util.Fatalf("creating a socket pair: %v", err)
	}
	conn := os.NewFile(uintptr(pair[0]), "connection")
	remote := os.NewFile(uintptr(pair[1]), "sandbox end")
	err = c.PortForward(&sentryapi.PortForwardOpts{
		Port:        uint16(port),
		FilePayload: urpc.FilePayload{Files: []*os.File{remote}},
	})
	remote.Close()
	if err != nil {
		util.Fatalf("connecting to port %d: %v", port, err)
	}
	relay(conn)
	return subcommands.ExitSuccess
}

func relay(conn *os.File) {
	fd := int(conn.Fd())
	go func() {
		io.Copy(conn, os.Stdin)
		unix.Shutdown(fd, unix.SHUT_WR)
	}()
	io.Copy(os.Stdout, conn)
	os.Stdout.Close()
	for {
		_, err := unix.Poll([]unix.PollFd{{Fd: int32(fd)}}, -1)
		if err != unix.EINTR {
			return
		}
	}
}
