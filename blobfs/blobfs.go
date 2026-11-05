package blobfs

import (
	"encoding/json"
	"fmt"
	"path"

	specs "github.com/opencontainers/runtime-spec/specs-go"
	"golang.org/x/sys/unix"
	"gvisor.dev/gvisor/pkg/lisafs"
	"gvisor.dev/gvisor/pkg/seccomp"

	"sbx-gvisor/fdtable"
)

const (
	Annotation = "dev.in3pre3.blobfs.sources"
	SocketName = "blobfs.sock"
	FilesDir   = "files"
)

type Extension struct{}

func (Extension) Name() string {
	return "in3pre3-blobfs"
}

func (Extension) TryHandleMount(spec *specs.Spec, mount *specs.Mount, mountPath string, readonly bool) (lisafs.ConnectionImpl, lisafs.ConnectionOpts, error) {
	if mount == nil || spec == nil {
		return nil, lisafs.ConnectionOpts{}, nil
	}
	claimed, err := claims(spec, mount.Source)
	if err != nil || !claimed {
		return nil, lisafs.ConnectionOpts{}, err
	}
	if !readonly {
		return nil, lisafs.ConnectionOpts{}, fmt.Errorf("blobfs mount %q must be read-only", mountPath)
	}
	m, err := newMount(mountPath)
	if err != nil {
		return nil, lisafs.ConnectionOpts{}, fmt.Errorf("blobfs mount %q: %w", mountPath, err)
	}
	return m, lisafs.ConnectionOpts{Readonly: true, WalkStatSupported: true}, nil
}

func (Extension) SeccompRules() seccomp.SyscallRules {
	return seccomp.MakeSyscallRules(map[uintptr]seccomp.SyscallRule{
		unix.SYS_SOCKET: seccomp.PerArg{
			seccomp.EqualTo(unix.AF_UNIX),
			seccomp.EqualTo(unix.SOCK_STREAM | unix.SOCK_CLOEXEC),
			seccomp.EqualTo(0),
		},
		unix.SYS_CONNECT: seccomp.MatchAll{},
		unix.SYS_FCNTL: seccomp.PerArg{
			seccomp.AnyValue{},
			seccomp.EqualTo(unix.F_DUPFD_CLOEXEC),
			seccomp.EqualTo(fdtable.Size - 1),
		},
	})
}

func claims(spec *specs.Spec, source string) (bool, error) {
	raw, ok := spec.Annotations[Annotation]
	if !ok || source == "" {
		return false, nil
	}
	var sources []string
	if err := json.Unmarshal([]byte(raw), &sources); err != nil {
		return false, fmt.Errorf("annotation %s: %w", Annotation, err)
	}
	for _, s := range sources {
		if path.Clean(s) == path.Clean(source) {
			return true, nil
		}
	}
	return false, nil
}
