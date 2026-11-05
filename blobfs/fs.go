package blobfs

import (
	"path"
	"regexp"
	"sort"
	"strings"
	"sync"

	"golang.org/x/sys/unix"
	"gvisor.dev/gvisor/pkg/abi/linux"
	"gvisor.dev/gvisor/pkg/lisafs"
	"gvisor.dev/gvisor/pkg/marshal/primitive"

	"sbx-gvisor/fdtable"
)

var fileNameRe = regexp.MustCompile(`^[0-9A-Za-z._-]{1,255}$`)

type result struct {
	e     *entry
	errno unix.Errno
}

type listing struct {
	names  []string
	byName map[string]*entry
}

type mount struct {
	client  *client
	filesFD int

	mu        sync.Mutex
	immutable bool
	stats     map[string]result
	lists     map[string]*listing
	files     map[string]string
	inos      map[string]uint64
	nextIno   uint64
}

func newMount(mountPath string) (*mount, error) {
	filesFD, err := unix.Open(path.Join(mountPath, FilesDir), unix.O_PATH|unix.O_DIRECTORY|unix.O_NOFOLLOW|unix.O_CLOEXEC, 0)
	if err != nil {
		return nil, err
	}
	fdtable.Grow(filesFD)
	m := &mount{
		filesFD: filesFD,
		stats:   make(map[string]result),
		lists:   make(map[string]*listing),
		files:   make(map[string]string),
		inos:    make(map[string]uint64),
	}
	c, err := dial(path.Join(mountPath, SocketName), m.applyPush)
	if err != nil {
		unix.Close(filesFD)
		return nil, err
	}
	m.client = c
	return m, nil
}

func (m *mount) applyPush(p *push) {
	lists := make(map[string]*listing, len(p.Lists))
	for i := range p.Lists {
		lists[p.Lists[i].Path] = newListing(p.Lists[i].Entries)
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	m.immutable = true
	for p, l := range lists {
		if _, ok := m.lists[p]; !ok {
			m.lists[p] = l
		}
	}
	for _, f := range p.Files {
		if validFile(f.File) {
			m.files[f.Path] = f.File
		}
	}
}

func (m *mount) Mount(c *lisafs.Connection, mountNode *lisafs.Node) (*lisafs.ControlFD, lisafs.Statx, int, error) {
	e, err := m.stat("")
	if err != nil {
		return nil, lisafs.Statx{}, -1, err
	}
	if e.Type != "dir" {
		return nil, lisafs.Statx{}, -1, unix.ENOTDIR
	}
	stat := m.statx("", e)
	root := &controlFD{m: m, path: ""}
	mountNode.IncRef()
	root.ControlFD.Init(c, mountNode, linux.FileMode(stat.Mode), root)
	return root.FD(), stat, -1, nil
}

func (m *mount) MaxMessageSize() uint32 {
	return lisafs.MaxMessageSize()
}

func (m *mount) SupportedMessages() []lisafs.MID {
	return []lisafs.MID{
		lisafs.Mount,
		lisafs.Channel,
		lisafs.FStat,
		lisafs.SetStat,
		lisafs.Walk,
		lisafs.WalkStat,
		lisafs.OpenAt,
		lisafs.OpenCreateAt,
		lisafs.Close,
		lisafs.FSync,
		lisafs.PWrite,
		lisafs.PRead,
		lisafs.MkdirAt,
		lisafs.MknodAt,
		lisafs.SymlinkAt,
		lisafs.LinkAt,
		lisafs.FStatFS,
		lisafs.FAllocate,
		lisafs.ReadLinkAt,
		lisafs.UnlinkAt,
		lisafs.RenameAt,
		lisafs.Getdents64,
		lisafs.FGetXattr,
		lisafs.FSetXattr,
		lisafs.FListXattr,
		lisafs.FRemoveXattr,
		lisafs.RenameAt2,
	}
}

func join(dir, name string) string {
	if dir == "" {
		return name
	}
	return dir + "/" + name
}

func split(p string) (string, string) {
	i := strings.LastIndexByte(p, '/')
	if i < 0 {
		return "", p
	}
	return p[:i], p[i+1:]
}

func validName(name string) bool {
	return name != "" && name != "." && name != ".." && len(name) <= 255 &&
		!strings.ContainsAny(name, "/\x00")
}

func validFile(name string) bool {
	return fileNameRe.MatchString(name) && name != "." && name != ".."
}

func validEntry(e *entry) bool {
	switch e.Type {
	case "dir", "file":
		return true
	case "symlink":
		return e.Target != "" && len(e.Target) <= 4095 && !strings.ContainsRune(e.Target, 0)
	default:
		return false
	}
}

func (m *mount) ino(p string) uint64 {
	m.mu.Lock()
	defer m.mu.Unlock()
	if ino, ok := m.inos[p]; ok {
		return ino
	}
	m.nextIno++
	m.inos[p] = m.nextIno
	return m.nextIno
}

func (m *mount) cached(p string) (result, bool) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if r, ok := m.stats[p]; ok {
		return r, true
	}
	if p == "" || !m.immutable {
		return result{}, false
	}
	parent, name := split(p)
	l, ok := m.lists[parent]
	if !ok {
		return result{}, false
	}
	if e, ok := l.byName[name]; ok {
		return result{e: e}, true
	}
	return result{errno: unix.ENOENT}, true
}

func (m *mount) isImmutable() bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.immutable
}

func (m *mount) stat(p string) (*entry, error) {
	if r, ok := m.cached(p); ok {
		return r.get()
	}
	if p != "" && m.isImmutable() {
		parent, _ := split(p)
		if _, err := m.list(parent); err == nil {
			if r, ok := m.cached(p); ok {
				return r.get()
			}
		} else if err == unix.ENOENT || err == unix.ENOTDIR {
			return nil, err
		}
	}
	resp, err := m.client.call("stat", p)
	if err != nil {
		return nil, err
	}
	r := result{errno: errnoOf(resp.Error)}
	if resp.Error == "" {
		if resp.Entry == nil || !validEntry(resp.Entry) {
			return nil, unix.EIO
		}
		r = result{e: resp.Entry}
	}
	if resp.Cache {
		m.mu.Lock()
		m.immutable = true
		m.stats[p] = r
		m.mu.Unlock()
	}
	return r.get()
}

func (r result) get() (*entry, error) {
	if r.e == nil {
		if r.errno == 0 {
			return nil, unix.EIO
		}
		return nil, r.errno
	}
	return r.e, nil
}

func (m *mount) list(p string) (*listing, error) {
	m.mu.Lock()
	l, ok := m.lists[p]
	m.mu.Unlock()
	if ok {
		return l, nil
	}
	resp, err := m.client.call("list", p)
	if err != nil {
		return nil, err
	}
	if resp.Error != "" {
		errno := errnoOf(resp.Error)
		if resp.Cache && errno == unix.ENOENT {
			m.mu.Lock()
			m.immutable = true
			m.stats[p] = result{errno: errno}
			m.mu.Unlock()
		}
		return nil, errno
	}
	l = newListing(resp.Entries)
	if resp.Cache {
		m.mu.Lock()
		m.immutable = true
		m.lists[p] = l
		m.mu.Unlock()
	}
	return l, nil
}

func newListing(entries []entry) *listing {
	l := &listing{byName: make(map[string]*entry, len(entries))}
	for i := range entries {
		e := &entries[i]
		if !validName(e.Name) || !validEntry(e) {
			continue
		}
		if _, dup := l.byName[e.Name]; dup {
			continue
		}
		l.byName[e.Name] = e
		l.names = append(l.names, e.Name)
	}
	sort.Strings(l.names)
	return l
}

func (m *mount) file(p string) (string, error) {
	m.mu.Lock()
	name, ok := m.files[p]
	m.mu.Unlock()
	if ok {
		return name, nil
	}
	resp, err := m.client.call("open", p)
	if err != nil {
		return "", err
	}
	if resp.Error != "" {
		return "", errnoOf(resp.Error)
	}
	if !validFile(resp.File) {
		return "", unix.EIO
	}
	if resp.Cache {
		m.mu.Lock()
		m.immutable = true
		m.files[p] = resp.File
		m.mu.Unlock()
	}
	return resp.File, nil
}

func timestamp(ms int64) lisafs.StatxTimestamp {
	if ms < 0 {
		ms = 0
	}
	return lisafs.StatxTimestamp{Sec: ms / 1000, Nsec: uint32(ms%1000) * 1e6}
}

func (m *mount) statx(p string, e *entry) lisafs.Statx {
	mode := uint32(unix.S_IFREG)
	nlink := uint32(1)
	size := e.Size
	switch e.Type {
	case "dir":
		mode = unix.S_IFDIR
		nlink = 2
	case "symlink":
		mode = unix.S_IFLNK
		size = uint64(len(e.Target))
	}
	ts := timestamp(e.Mtime)
	return lisafs.Statx{
		Mask:    unix.STATX_BASIC_STATS | unix.STATX_BTIME,
		Blksize: 4096,
		Nlink:   nlink,
		Mode:    uint16(mode | e.Mode&0o7777),
		Ino:     m.ino(p),
		Size:    size,
		Blocks:  (size + 511) / 512,
		Atime:   ts,
		Btime:   ts,
		Ctime:   ts,
		Mtime:   ts,
	}
}

func direntType(e *entry) uint8 {
	switch e.Type {
	case "dir":
		return unix.DT_DIR
	case "symlink":
		return unix.DT_LNK
	default:
		return unix.DT_REG
	}
}

type controlFD struct {
	lisafs.ControlFD
	m    *mount
	path string
}

var _ lisafs.ControlFDImpl = (*controlFD)(nil)

func (fd *controlFD) FD() *lisafs.ControlFD {
	if fd == nil {
		return nil
	}
	return &fd.ControlFD
}

func (fd *controlFD) Close() {}

func (fd *controlFD) Stat() (lisafs.Statx, error) {
	e, err := fd.m.stat(fd.path)
	if err != nil {
		return lisafs.Statx{}, err
	}
	return fd.m.statx(fd.path, e), nil
}

func (fd *controlFD) SetStat(stat lisafs.SetStatReq) (uint32, error) {
	return stat.Mask, unix.EROFS
}

func (fd *controlFD) child(name string, stat lisafs.Statx) *controlFD {
	parentNode := fd.Node()
	var childNode *lisafs.Node
	parentNode.WithChildrenMu(func() {
		childNode = parentNode.LookupChildLocked(name)
		if childNode == nil {
			childNode = &lisafs.Node{}
			childNode.InitLocked(name, parentNode)
		} else {
			childNode.IncRef()
		}
	})
	child := &controlFD{m: fd.m, path: join(fd.path, name)}
	child.ControlFD.Init(fd.Conn(), childNode, linux.FileMode(stat.Mode), child)
	return child
}

func (fd *controlFD) Walk(name string) (*lisafs.ControlFD, lisafs.Statx, error) {
	p := join(fd.path, name)
	e, err := fd.m.stat(p)
	if err != nil {
		return nil, lisafs.Statx{}, err
	}
	stat := fd.m.statx(p, e)
	return fd.child(name, stat).FD(), stat, nil
}

func (fd *controlFD) WalkStat(names lisafs.StringArray, recordStat func(lisafs.Statx)) error {
	cur := fd.path
	isDir := fd.IsDir()
	if len(names) > 0 && names[0] == "" {
		e, err := fd.m.stat(cur)
		if err != nil {
			return err
		}
		recordStat(fd.m.statx(cur, e))
		isDir = e.Type == "dir"
		names = names[1:]
	}
	if fd.IsSymlink() {
		return nil
	}
	for _, name := range names {
		if !isDir {
			return unix.ENOTDIR
		}
		p := join(cur, name)
		e, err := fd.m.stat(p)
		if err == unix.ENOENT {
			break
		}
		if err != nil {
			return err
		}
		recordStat(fd.m.statx(p, e))
		if e.Type == "symlink" {
			break
		}
		cur = p
		isDir = e.Type == "dir"
	}
	return nil
}

func (fd *controlFD) Open(flags uint32) (*lisafs.OpenFD, int, error) {
	if flags&unix.O_ACCMODE != unix.O_RDONLY || flags&unix.O_TRUNC != 0 {
		return nil, -1, unix.EROFS
	}
	if fd.IsDir() {
		ofd := &openFD{cfd: fd, hostFD: -1}
		ofd.OpenFD.Init(fd.FD(), flags, ofd)
		return ofd.FD(), -1, nil
	}
	if !fd.IsRegular() {
		return nil, -1, unix.EINVAL
	}
	e, err := fd.m.stat(fd.path)
	if err != nil {
		return nil, -1, err
	}
	file, err := fd.m.file(fd.path)
	if err != nil {
		return nil, -1, err
	}
	hostFD, err := unix.Openat(fd.m.filesFD, file, unix.O_RDONLY|unix.O_NOFOLLOW|unix.O_CLOEXEC|unix.O_NONBLOCK, 0)
	if err != nil {
		return nil, -1, unix.EIO
	}
	var st unix.Statx_t
	if err := unix.Statx(hostFD, "", unix.AT_EMPTY_PATH, unix.STATX_TYPE|unix.STATX_SIZE, &st); err != nil ||
		uint32(st.Mode)&unix.S_IFMT != unix.S_IFREG || st.Size != e.Size {
		unix.Close(hostFD)
		return nil, -1, unix.EIO
	}
	donated, err := unix.Dup(hostFD)
	if err != nil {
		donated = -1
	}
	ofd := &openFD{cfd: fd, hostFD: hostFD}
	ofd.OpenFD.Init(fd.FD(), flags, ofd)
	return ofd.FD(), donated, nil
}

func (fd *controlFD) OpenCreate(linux.FileMode, lisafs.UID, lisafs.GID, string, uint32) (*lisafs.ControlFD, lisafs.Statx, *lisafs.OpenFD, int, error) {
	return nil, lisafs.Statx{}, nil, -1, unix.EROFS
}

func (fd *controlFD) Mkdir(linux.FileMode, lisafs.UID, lisafs.GID, string) (*lisafs.ControlFD, lisafs.Statx, error) {
	return nil, lisafs.Statx{}, unix.EROFS
}

func (fd *controlFD) Mknod(linux.FileMode, lisafs.UID, lisafs.GID, string, uint32, uint32) (*lisafs.ControlFD, lisafs.Statx, error) {
	return nil, lisafs.Statx{}, unix.EROFS
}

func (fd *controlFD) Symlink(string, string, lisafs.UID, lisafs.GID) (*lisafs.ControlFD, lisafs.Statx, error) {
	return nil, lisafs.Statx{}, unix.EROFS
}

func (fd *controlFD) Link(lisafs.ControlFDImpl, string) (*lisafs.ControlFD, lisafs.Statx, error) {
	return nil, lisafs.Statx{}, unix.EROFS
}

func (fd *controlFD) StatFS() (lisafs.StatFS, error) {
	return lisafs.StatFS{
		Type:       linux.V9FS_MAGIC,
		BlockSize:  4096,
		NameLength: 255,
	}, nil
}

func (fd *controlFD) Readlink(getLinkBuf func(uint32) []byte) (uint16, error) {
	e, err := fd.m.stat(fd.path)
	if err != nil {
		return 0, err
	}
	if e.Type != "symlink" {
		return 0, unix.EINVAL
	}
	buf := getLinkBuf(uint32(len(e.Target)))
	return uint16(copy(buf, e.Target)), nil
}

func (fd *controlFD) Connect(uint32) (int, error) {
	return -1, unix.ECONNREFUSED
}

func (fd *controlFD) ConnectWithCreds(uint32, lisafs.UID, lisafs.GID) (int, error) {
	return -1, unix.ECONNREFUSED
}

func (fd *controlFD) BindAt(string, uint32, linux.FileMode, lisafs.UID, lisafs.GID) (*lisafs.ControlFD, lisafs.Statx, *lisafs.BoundSocketFD, int, error) {
	return nil, lisafs.Statx{}, nil, -1, unix.EROFS
}

func (fd *controlFD) Unlink(string, uint32) error {
	return unix.EROFS
}

func (fd *controlFD) RenameAt(string, lisafs.ControlFDImpl, string) error {
	return unix.EROFS
}

func (fd *controlFD) RenameAt2(string, lisafs.ControlFDImpl, string, uint32) error {
	return unix.EROFS
}

func (fd *controlFD) Renamed() {}

func (fd *controlFD) GetXattr(string, uint32, func(uint32) []byte) (uint16, error) {
	return 0, unix.ENODATA
}

func (fd *controlFD) SetXattr(string, string, uint32) error {
	return unix.EROFS
}

func (fd *controlFD) ListXattr(uint64) (lisafs.StringArray, error) {
	return nil, nil
}

func (fd *controlFD) RemoveXattr(string) error {
	return unix.EROFS
}

type openFD struct {
	lisafs.OpenFD
	cfd    *controlFD
	hostFD int

	mu      sync.Mutex
	listing *listing
	pos     int
}

var _ lisafs.OpenFDImpl = (*openFD)(nil)

func (fd *openFD) FD() *lisafs.OpenFD {
	if fd == nil {
		return nil
	}
	return &fd.OpenFD
}

func (fd *openFD) Close() {
	if fd.hostFD >= 0 {
		unix.Close(fd.hostFD)
		fd.hostFD = -1
	}
}

func (fd *openFD) Stat() (lisafs.Statx, error) {
	return fd.cfd.Stat()
}

func (fd *openFD) Sync() error {
	return nil
}

func (fd *openFD) Write([]byte, uint64) (uint64, error) {
	return 0, unix.EBADF
}

func (fd *openFD) Read(buf []byte, off uint64) (uint64, error) {
	if fd.hostFD < 0 {
		return 0, unix.EISDIR
	}
	var total int
	for total < len(buf) {
		n, err := unix.Pread(fd.hostFD, buf[total:], int64(off)+int64(total))
		if err == unix.EINTR {
			continue
		}
		if err != nil {
			return 0, err
		}
		if n == 0 {
			break
		}
		total += n
	}
	return uint64(total), nil
}

func (fd *openFD) Allocate(uint64, uint64, uint64) error {
	return unix.EROFS
}

func (fd *openFD) Flush() error {
	return nil
}

func (fd *openFD) Getdent64(count uint32, seek0 bool, recordDirent func(lisafs.Dirent64)) error {
	fd.mu.Lock()
	defer fd.mu.Unlock()
	if seek0 || fd.listing == nil {
		l, err := fd.cfd.m.list(fd.cfd.path)
		if err != nil {
			return err
		}
		fd.listing = l
		fd.pos = 0
	}
	var written uint32
	for fd.pos < len(fd.listing.names) {
		name := fd.listing.names[fd.pos]
		d := lisafs.Dirent64{
			Ino:  primitive.Uint64(fd.cfd.m.ino(join(fd.cfd.path, name))),
			Off:  primitive.Uint64(fd.pos + 1),
			Type: primitive.Uint8(direntType(fd.listing.byName[name])),
			Name: lisafs.SizedString(name),
		}
		size := uint32(d.SizeBytes())
		if written+size > count {
			break
		}
		recordDirent(d)
		written += size
		fd.pos++
	}
	return nil
}

func (fd *openFD) Renamed() {}
