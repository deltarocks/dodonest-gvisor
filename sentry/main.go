package main

import (
	"gvisor.dev/gvisor/runsc/cli/sentrycli"
	"gvisor.dev/gvisor/runsc/gvisorbinaries"

	_ "sbx-gvisor/vsock"
)

func main() {
	sentrycli.Main(&gvisorbinaries.GvisorSentry)
}
