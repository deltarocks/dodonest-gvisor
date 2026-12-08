package main

import (
	"fmt"
	"os"
)

func main() {
	commands := map[string]func([]string) error{
		"serve":  serve,
		"attach": attach,
		"tun":    tunMain,
		"peer":   peer,
	}
	if len(os.Args) < 2 || commands[os.Args[1]] == nil {
		fmt.Fprintln(os.Stderr, "usage: sbx-egress serve|attach|tun|peer [flags]")
		os.Exit(2)
	}
	if err := commands[os.Args[1]](os.Args[2:]); err != nil {
		fmt.Fprintf(os.Stderr, "sbx-egress %s: %v\n", os.Args[1], err)
		os.Exit(1)
	}
}
