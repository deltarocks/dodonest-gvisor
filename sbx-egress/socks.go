package main

import (
	"bytes"
	"context"
	"crypto/subtle"
	"errors"
	"io"
	"net"
	"net/netip"
	"time"
)

type socksConfig struct {
	Username string `json:"username"`
	Password string `json:"password"`
}

type socksServer struct {
	socksConfig
	up       upstream
	listener net.Listener
}

func newSocksServer(cfg socksConfig, up upstream) (*socksServer, error) {
	if cfg.Username == "" || cfg.Password == "" {
		return nil, errors.New("the SOCKS5 listener needs a username and a password")
	}
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return nil, err
	}
	return &socksServer{socksConfig: cfg, up: up, listener: listener}, nil
}

func (s *socksServer) serve(ctx context.Context) {
	for {
		c, err := s.listener.Accept()
		if err != nil {
			return
		}
		go s.accept(ctx, c)
	}
}

func (s *socksServer) accept(ctx context.Context, c net.Conn) {
	defer c.Close()
	c.SetDeadline(time.Now().Add(10 * time.Second))
	host, port, err := s.request(c)
	if err != nil {
		return
	}
	c.SetDeadline(time.Time{})
	dialing, cancel := context.WithTimeout(ctx, 30*time.Second)
	up, err := s.up.dialTCP(dialing, host, port)
	cancel()
	if err != nil {
		socksReply(c, 4)
		return
	}
	if err := socksReply(c, 0); err != nil {
		up.Close()
		return
	}
	relay(ctx, c, up)
}

func socksReply(c net.Conn, code byte) error {
	_, err := c.Write([]byte{5, code, 0, 1, 0, 0, 0, 0, 0, 0})
	return err
}

func readBytes(r io.Reader, size int) ([]byte, error) {
	data := make([]byte, size)
	_, err := io.ReadFull(r, data)
	return data, err
}

func readSized(r io.Reader) ([]byte, error) {
	size, err := readBytes(r, 1)
	if err != nil {
		return nil, err
	}
	return readBytes(r, int(size[0]))
}

func (s *socksServer) request(c net.Conn) (string, uint16, error) {
	if err := s.authenticate(c); err != nil {
		return "", 0, err
	}
	head, err := readBytes(c, 4)
	if err != nil {
		return "", 0, err
	}
	if head[1] != 1 {
		socksReply(c, 7)
		return "", 0, errors.New("only CONNECT is supported")
	}
	var host string
	switch head[3] {
	case 1, 4:
		size := 4
		if head[3] == 4 {
			size = 16
		}
		raw, err := readBytes(c, size)
		if err != nil {
			return "", 0, err
		}
		addr, _ := netip.AddrFromSlice(raw)
		host = addr.String()
	case 3:
		name, err := readSized(c)
		if err != nil {
			return "", 0, err
		}
		host = string(name)
	default:
		socksReply(c, 8)
		return "", 0, errors.New("unknown address type")
	}
	port, err := readBytes(c, 2)
	if err != nil {
		return "", 0, err
	}
	return host, uint16(port[0])<<8 | uint16(port[1]), nil
}

func (s *socksServer) authenticate(c net.Conn) error {
	version, err := readBytes(c, 1)
	if err != nil {
		return err
	}
	if version[0] != 5 {
		return errors.New("not SOCKS5")
	}
	methods, err := readSized(c)
	if err != nil {
		return err
	}
	if !bytes.Contains(methods, []byte{2}) {
		c.Write([]byte{5, 0xff})
		return errors.New("no password offered")
	}
	if _, err := c.Write([]byte{5, 2}); err != nil {
		return err
	}
	if version, err = readBytes(c, 1); err != nil {
		return err
	}
	username, err := readSized(c)
	if err != nil {
		return err
	}
	password, err := readSized(c)
	if err != nil {
		return err
	}
	if version[0] != 1 ||
		subtle.ConstantTimeCompare(username, []byte(s.Username))&
			subtle.ConstantTimeCompare(password, []byte(s.Password)) != 1 {
		c.Write([]byte{1, 1})
		return errors.New("wrong credentials")
	}
	_, err = c.Write([]byte{1, 0})
	return err
}
