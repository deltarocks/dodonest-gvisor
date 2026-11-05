package fdtable

import "golang.org/x/sys/unix"

const Size = 4096

// Growing the table of a multithreaded process waits for synchronize_rcu(),
// see expand_fdtable in https://github.com/torvalds/linux/blob/master/fs/file.c
func Grow(fd int) {
	if dup, err := unix.FcntlInt(uintptr(fd), unix.F_DUPFD_CLOEXEC, Size-1); err == nil {
		unix.Close(dup)
	}
}
