package main

import (
	"gvisor.dev/gvisor/runsc/cli/maincli"
	"gvisor.dev/gvisor/runsc/fsgofer/extension"

	"sbx-gvisor/blobfs"
	"sbx-gvisor/storefs"
)

func main() {
	extension.Register(blobfs.Extension{})
	extension.Register(storefs.Extension{})
	maincli.Main()
}
