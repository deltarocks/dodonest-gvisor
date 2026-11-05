package blobfs

import (
	"encoding/binary"
	"encoding/json"
	"errors"
	"sync"

	"golang.org/x/sys/unix"
)

const maxFrame = 64 << 20

type entry struct {
	Name   string `json:"name,omitempty"`
	Type   string `json:"type"`
	Mode   uint32 `json:"mode"`
	Size   uint64 `json:"size"`
	Mtime  int64  `json:"mtime"`
	Target string `json:"target,omitempty"`
}

type request struct {
	ID   uint64 `json:"id"`
	Op   string `json:"op"`
	Path string `json:"path"`
}

type pushList struct {
	Path    string  `json:"path"`
	Entries []entry `json:"entries"`
}

type pushFile struct {
	Path string `json:"path"`
	File string `json:"file"`
}

type push struct {
	Lists []pushList `json:"lists"`
	Files []pushFile `json:"files"`
}

type response struct {
	ID      uint64  `json:"id"`
	Error   string  `json:"error,omitempty"`
	Cache   bool    `json:"cache,omitempty"`
	Entry   *entry  `json:"entry,omitempty"`
	Entries []entry `json:"entries,omitempty"`
	File    string  `json:"file,omitempty"`
	Push    *push   `json:"push,omitempty"`
}

type client struct {
	fd      int
	writeMu sync.Mutex
	mu      sync.Mutex
	nextID  uint64
	pending map[uint64]chan *response
	broken  bool
	onPush  func(*push)
}

func dial(path string, onPush func(*push)) (*client, error) {
	fd, err := unix.Socket(unix.AF_UNIX, unix.SOCK_STREAM|unix.SOCK_CLOEXEC, 0)
	if err != nil {
		return nil, err
	}
	if err := unix.Connect(fd, &unix.SockaddrUnix{Name: path}); err != nil {
		unix.Close(fd)
		return nil, err
	}
	c := &client{fd: fd, pending: make(map[uint64]chan *response), onPush: onPush}
	go c.readLoop()
	return c, nil
}

func (c *client) call(op, path string) (*response, error) {
	ch := make(chan *response, 1)
	c.mu.Lock()
	if c.broken {
		c.mu.Unlock()
		return nil, unix.EIO
	}
	c.nextID++
	id := c.nextID
	c.pending[id] = ch
	c.mu.Unlock()

	payload, err := json.Marshal(request{ID: id, Op: op, Path: path})
	if err != nil {
		c.drop(id)
		return nil, unix.EIO
	}
	frame := make([]byte, 4+len(payload))
	binary.BigEndian.PutUint32(frame, uint32(len(payload)))
	copy(frame[4:], payload)
	c.writeMu.Lock()
	err = writeAll(c.fd, frame)
	c.writeMu.Unlock()
	if err != nil {
		c.fail()
	}
	resp := <-ch
	if resp == nil {
		return nil, unix.EIO
	}
	return resp, nil
}

func (c *client) drop(id uint64) {
	c.mu.Lock()
	delete(c.pending, id)
	c.mu.Unlock()
}

func (c *client) fail() {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.broken {
		return
	}
	c.broken = true
	for id, ch := range c.pending {
		close(ch)
		delete(c.pending, id)
	}
}

func (c *client) readLoop() {
	defer c.fail()
	var header [4]byte
	for {
		if err := readFull(c.fd, header[:]); err != nil {
			return
		}
		n := binary.BigEndian.Uint32(header[:])
		if n > maxFrame {
			return
		}
		payload := make([]byte, n)
		if err := readFull(c.fd, payload); err != nil {
			return
		}
		var resp response
		if err := json.Unmarshal(payload, &resp); err != nil {
			return
		}
		if resp.Push != nil {
			if c.onPush != nil {
				c.onPush(resp.Push)
			}
			continue
		}
		c.mu.Lock()
		ch, ok := c.pending[resp.ID]
		delete(c.pending, resp.ID)
		c.mu.Unlock()
		if ok {
			ch <- &resp
		}
	}
}

var errClosed = errors.New("blobfs: connection closed")

func readFull(fd int, buf []byte) error {
	for len(buf) > 0 {
		n, err := unix.Read(fd, buf)
		if err == unix.EINTR {
			continue
		}
		if err != nil {
			return err
		}
		if n == 0 {
			return errClosed
		}
		buf = buf[n:]
	}
	return nil
}

func writeAll(fd int, buf []byte) error {
	for len(buf) > 0 {
		n, err := unix.Write(fd, buf)
		if err == unix.EINTR {
			continue
		}
		if err != nil {
			return err
		}
		buf = buf[n:]
	}
	return nil
}

func errnoOf(name string) unix.Errno {
	switch name {
	case "ENOENT":
		return unix.ENOENT
	case "ENOTDIR":
		return unix.ENOTDIR
	case "EISDIR":
		return unix.EISDIR
	case "EACCES":
		return unix.EACCES
	case "ELOOP":
		return unix.ELOOP
	case "ENAMETOOLONG":
		return unix.ENAMETOOLONG
	default:
		return unix.EIO
	}
}
