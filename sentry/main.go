package main

import (
	"golang.org/x/sys/unix"
	"gvisor.dev/gvisor/runsc/cli/sentrycli"
	"gvisor.dev/gvisor/runsc/gvisorbinaries"

	"sbx-gvisor/fdtable"
	_ "sbx-gvisor/vsock"
)

func main() {
	if fd, err := unix.Open("/", unix.O_PATH|unix.O_CLOEXEC, 0); err == nil {
		fdtable.Grow(fd)
		unix.Close(fd)
	}
	sentrycli.Main(&gvisorbinaries.GvisorSentry)
}
