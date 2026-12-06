package main

import (
	"github.com/google/subcommands"
	"gvisor.dev/gvisor/runsc/cli/maincli"
	"gvisor.dev/gvisor/runsc/fsgofer/extension"

	"sbx-gvisor/blobfs"
	"sbx-gvisor/connect"
	"sbx-gvisor/storefs"
)

func main() {
	extension.Register(blobfs.Extension{})
	extension.Register(storefs.Extension{})
	subcommands.Register(new(connect.Command), "")
	maincli.Main()
}
