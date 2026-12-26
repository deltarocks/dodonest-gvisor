package main

import (
	"context"
	"fmt"
	"io"
	"net"
	"strings"
	"testing"
	"time"
)

func startSocks(t *testing.T, dialer map[string]any) string {
	t.Helper()
	e := startEgressWith(t, map[string]any{
		"dialer": dialer,
		"socks":  map[string]string{"username": "bot", "password": "random"},
	}, false)
	return e.wait(t, 0, time.Second, is("event", "ready"))["socks"].(string)
}

func throughSocks(address, password, host string, port uint16, payload string) (string, error) {
	client := &proxy{kind: "socks5", address: address, username: "bot", password: password}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	c, err := client.connect(ctx, host, port)
	if err != nil {
		return "", err
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(10 * time.Second))
	if _, err := io.WriteString(c, payload); err != nil {
		return "", err
	}
	c.(*net.TCPConn).CloseWrite()
	data, err := io.ReadAll(c)
	return string(data), err
}

func TestSocksListenerGoesThroughEveryUpstream(t *testing.T) {
	names := map[string]string{"name:echo.test:443": echo(t)}
	w := newWg(t)
	socks := startProxy(t, "socks5", "127.0.0.1:0", "user", "pass", names)
	http := startProxy(t, "http", "127.0.0.1:0", "user", "pass", names)
	for _, c := range []struct {
		dialer map[string]any
		port   uint16
	}{
		{map[string]any{"kind": "socks5", "address": socks.listener.Addr().String(), "username": "user", "password": "pass"}, 443},
		{map[string]any{"kind": "http", "address": http.listener.Addr().String(), "username": "user", "password": "pass"}, 443},
		{map[string]any{"kind": "wireguard", "config": w.config("127.0.0.1")}, 7},
	} {
		t.Run(c.dialer["kind"].(string), func(t *testing.T) {
			address := startSocks(t, c.dialer)
			if got, err := throughSocks(address, "random", "echo.test", c.port, "hello"); err != nil || got != "hello" {
				t.Fatalf("echo %q, %v", got, err)
			}
			if _, err := throughSocks(address, "random", "missing.test", c.port, "x"); err == nil {
				t.Fatal("an unknown name connected")
			}
			if _, err := throughSocks(address, "wrong", "echo.test", c.port, "x"); err == nil || !strings.Contains(err.Error(), "refused the username") {
				t.Fatalf("wrong password: %v", err)
			}
		})
	}
	w.peer.mu.Lock()
	defer w.peer.mu.Unlock()
	if !strings.Contains(fmt.Sprint(w.peer.events), "echo.test") {
		t.Fatalf("the name was not resolved through the tunnel: %v", w.peer.events)
	}
}

func TestSocksListenerNeedsAPassword(t *testing.T) {
	client := &proxy{kind: "socks5", address: startSocks(t, map[string]any{"kind": "direct"})}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if _, err := client.connect(ctx, "127.0.0.1", 1); err == nil || !strings.Contains(err.Error(), "authentication method") {
		t.Fatalf("no password: %v", err)
	}
}
