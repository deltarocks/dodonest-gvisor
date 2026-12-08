package main

import (
	"bufio"
	"context"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/netip"
	"os"
	"strconv"
	"strings"
	"time"

	"golang.org/x/net/dns/dnsmessage"
	"golang.zx2c4.com/wireguard/conn"
	"golang.zx2c4.com/wireguard/tun/netstack"
)

func peer(args []string) error {
	if len(args) != 0 {
		return fmt.Errorf("peer takes its configuration on stdin")
	}
	in := bufio.NewReader(os.Stdin)
	line, err := in.ReadBytes('\n')
	if err != nil {
		return err
	}
	var cfg struct {
		Config  string            `json:"config"`
		Records map[string]string `json:"records"`
	}
	if err := json.Unmarshal(line, &cfg); err != nil {
		return err
	}
	dev, tnet, wg, err := newWgDevice(cfg.Config, conn.NewDefaultBind())
	if err != nil {
		return err
	}
	defer dev.Close()
	port := 0
	if text, err := dev.IpcGet(); err == nil {
		for l := range strings.Lines(text) {
			if value, ok := strings.CutPrefix(strings.TrimSpace(l), "listen_port="); ok {
				port, _ = strconv.Atoi(value)
			}
		}
	}
	out := &status{out: json.NewEncoder(os.Stdout)}
	local := wg.addresses[0]
	services := []struct {
		port  uint16
		serve func(net.Conn)
	}{
		{7, func(c net.Conn) { io.Copy(c, c) }},
		{8, func(c net.Conn) { fmt.Fprintf(c, "%s\n", c.RemoteAddr()) }},
		{9, func(c net.Conn) { probeService(tnet, c) }},
		{53, func(c net.Conn) { recordsTCP(c, cfg.Records, out) }},
	}
	for _, service := range services {
		listener, err := tnet.ListenTCPAddrPort(netip.AddrPortFrom(local, service.port))
		if err != nil {
			return err
		}
		go func() {
			for {
				c, err := listener.Accept()
				if err != nil {
					return
				}
				go func() {
					defer c.Close()
					service.serve(c)
				}()
			}
		}()
	}
	dns, err := tnet.ListenUDPAddrPort(netip.AddrPortFrom(local, 53))
	if err != nil {
		return err
	}
	go serveRecords(dns, cfg.Records, out)
	out.emit(map[string]any{"event": "ready", "port": port})
	io.Copy(io.Discard, in)
	return nil
}

func probeService(tnet *netstack.Net, c net.Conn) {
	line, err := bufio.NewReader(c).ReadString('\n')
	if err != nil {
		return
	}
	target, err := netip.ParseAddrPort(strings.TrimSpace(line))
	if err != nil {
		fmt.Fprintf(c, "bad %v\n", err)
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	probe, err := tnet.DialContextTCPAddrPort(ctx, target)
	if err != nil {
		fmt.Fprintf(c, "closed %v\n", err)
		return
	}
	probe.Close()
	fmt.Fprintln(c, "open")
}

func serveRecords(dns net.PacketConn, records map[string]string, out *status) {
	buf := make([]byte, 65535)
	for {
		n, from, err := dns.ReadFrom(buf)
		if err != nil {
			return
		}
		if answer, ok := answerRecords(buf[:n], records, out, from.String()); ok {
			dns.WriteTo(answer, from)
		}
	}
}

func recordsTCP(c net.Conn, records map[string]string, out *status) {
	var size [2]byte
	if _, err := io.ReadFull(c, size[:]); err != nil {
		return
	}
	query := make([]byte, binary.BigEndian.Uint16(size[:]))
	if _, err := io.ReadFull(c, query); err != nil {
		return
	}
	if answer, ok := answerRecords(query, records, out, c.RemoteAddr().String()); ok {
		c.Write(append(binary.BigEndian.AppendUint16(nil, uint16(len(answer))), answer...))
	}
}

func answerRecords(query []byte, records map[string]string, out *status, from string) ([]byte, bool) {
	var p dnsmessage.Parser
	h, err := p.Start(query)
	if err != nil {
		return nil, false
	}
	q, err := p.Question()
	if err != nil {
		return nil, false
	}
	name := strings.TrimSuffix(q.Name.String(), ".")
	out.emit(map[string]any{"event": "dns", "name": name, "from": from})
	header := dnsmessage.Header{ID: h.ID, Response: true, Authoritative: true, RecursionDesired: h.RecursionDesired}
	addr, found := netip.Addr{}, false
	if value, ok := records[name]; ok {
		addr, _ = netip.ParseAddr(value)
		found = addr.Is4()
	}
	if !found {
		header.RCode = dnsmessage.RCodeNameError
	}
	b := dnsmessage.NewBuilder(nil, header)
	b.StartQuestions()
	b.Question(q)
	b.StartAnswers()
	if found && q.Type == dnsmessage.TypeA {
		b.AResource(dnsmessage.ResourceHeader{Name: q.Name, Class: dnsmessage.ClassINET, TTL: 5}, dnsmessage.AResource{A: addr.As4()})
	}
	answer, err := b.Finish()
	return answer, err == nil
}
