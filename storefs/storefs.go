package storefs

import (
	"encoding/json"
	"fmt"
	"path"
	"strings"

	specs "github.com/opencontainers/runtime-spec/specs-go"
	"golang.org/x/sys/unix"
	"gvisor.dev/gvisor/pkg/lisafs"
	"gvisor.dev/gvisor/pkg/log"
	"gvisor.dev/gvisor/pkg/seccomp"
	"gvisor.dev/gvisor/runsc/fsgofer"
)

const Annotation = "dev.in3pre3.storefs"

type config struct {
	Source string   `json:"source"`
	Allow  []string `json:"allow"`
	Extra  string   `json:"extra"`
}

type names struct {
	fixed   map[string]struct{}
	extraFD int
}

func validName(name string) bool {
	return name != "" && name != "." && name != ".." && !strings.ContainsRune(name, '/')
}

func (n *names) Allowed(name string) (allowed, volatile bool) {
	if _, ok := n.fixed[name]; ok {
		return true, false
	}
	if n.extraFD < 0 || !validName(name) {
		return false, false
	}
	fd, err := unix.Openat(n.extraFD, name, unix.O_PATH|unix.O_NOFOLLOW|unix.O_CLOEXEC, 0)
	if err != nil {
		if err != unix.ENOENT {
			log.Warningf("storefs: looking up extra name %q: %v", name, err)
		}
		return false, false
	}
	_ = unix.Close(fd)
	return true, true
}

func (n *names) Listing() (func(name string) bool, error) {
	extra := make(map[string]struct{})
	if n.extraFD >= 0 {
		fd, err := unix.Openat(n.extraFD, ".", unix.O_RDONLY|unix.O_DIRECTORY|unix.O_CLOEXEC, 0)
		if err != nil {
			return nil, err
		}
		defer unix.Close(fd)
		var buf [8192]byte
		for {
			read, err := unix.Getdents(fd, buf[:])
			if err != nil {
				return nil, err
			}
			if read <= 0 {
				break
			}
			_, _, found := unix.ParseDirent(buf[:read], -1, nil)
			for _, name := range found {
				extra[name] = struct{}{}
			}
		}
	}
	return func(name string) bool {
		if _, ok := n.fixed[name]; ok {
			return true
		}
		_, ok := extra[name]
		return ok
	}, nil
}

func openExtra(spec *specs.Spec, source string) (int, error) {
	for i := range spec.Mounts {
		if path.Clean(spec.Mounts[i].Source) == path.Clean(source) {
			return unix.Open(spec.Mounts[i].Destination, unix.O_PATH|unix.O_DIRECTORY|unix.O_NOFOLLOW|unix.O_CLOEXEC, 0)
		}
	}
	return -1, fmt.Errorf("%q is not mounted", source)
}

type Extension struct{}

func (Extension) Name() string {
	return "in3pre3-storefs"
}

func (Extension) TryHandleMount(spec *specs.Spec, mount *specs.Mount, mountPath string, readonly bool) (lisafs.ConnectionImpl, lisafs.ConnectionOpts, error) {
	if mount == nil || spec == nil || mount.Source == "" {
		return nil, lisafs.ConnectionOpts{}, nil
	}
	raw, ok := spec.Annotations[Annotation]
	if !ok {
		return nil, lisafs.ConnectionOpts{}, nil
	}
	var cfg config
	if err := json.Unmarshal([]byte(raw), &cfg); err != nil {
		return nil, lisafs.ConnectionOpts{}, fmt.Errorf("annotation %s: %w", Annotation, err)
	}
	if cfg.Source == "" || path.Clean(cfg.Source) != path.Clean(mount.Source) {
		return nil, lisafs.ConnectionOpts{}, nil
	}
	if !readonly {
		return nil, lisafs.ConnectionOpts{}, fmt.Errorf("storefs mount %q must be read-only", mountPath)
	}
	allow := make(map[string]struct{}, len(cfg.Allow))
	for _, name := range cfg.Allow {
		if !validName(name) {
			return nil, lisafs.ConnectionOpts{}, fmt.Errorf("storefs mount %q: bad name %q", mountPath, name)
		}
		allow[name] = struct{}{}
	}
	extraFD := -1
	if cfg.Extra != "" {
		var err error
		if extraFD, err = openExtra(spec, cfg.Extra); err != nil {
			return nil, lisafs.ConnectionOpts{}, fmt.Errorf("storefs mount %q: extra names: %w", mountPath, err)
		}
	}
	return fsgofer.NewConnectionImpl(&fsgofer.Config{
		RootAllow: &names{fixed: allow, extraFD: extraFD},
	}), fsgofer.ConnectionOpts(true), nil
}

func (Extension) SeccompRules() seccomp.SyscallRules {
	return seccomp.MakeSyscallRules(map[uintptr]seccomp.SyscallRule{})
}
