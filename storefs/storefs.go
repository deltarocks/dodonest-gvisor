package storefs

import (
	"encoding/json"
	"fmt"
	"path"
	"strings"

	specs "github.com/opencontainers/runtime-spec/specs-go"
	"gvisor.dev/gvisor/pkg/lisafs"
	"gvisor.dev/gvisor/pkg/seccomp"
	"gvisor.dev/gvisor/runsc/fsgofer"
)

const Annotation = "dev.in3pre3.storefs"

type config struct {
	Source string   `json:"source"`
	Allow  []string `json:"allow"`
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
		if name == "" || name == "." || name == ".." || strings.ContainsRune(name, '/') {
			return nil, lisafs.ConnectionOpts{}, fmt.Errorf("storefs mount %q: bad name %q", mountPath, name)
		}
		allow[name] = struct{}{}
	}
	return fsgofer.NewConnectionImpl(&fsgofer.Config{
		RootAllow: allow,
	}), fsgofer.ConnectionOpts(true), nil
}

func (Extension) SeccompRules() seccomp.SyscallRules {
	return seccomp.MakeSyscallRules(map[uintptr]seccomp.SyscallRule{})
}
