package main

import (
	"gvisor.dev/gvisor/runsc/cli/maincli"
	"gvisor.dev/gvisor/runsc/fsgofer/extension"

	"sbx-gvisor/blobfs"
)

func main() {
	extension.Register(blobfs.Extension{})
	maincli.Main()
}
