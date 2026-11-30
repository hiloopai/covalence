package main

import (
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"
	"unicode/utf8"

	"github.com/containerd/containerd/v2/pkg/archive"
	"github.com/moby/sys/userns"
	"golang.org/x/sys/unix"
)

type snapshot struct {
	Entries []entry `json:"entries"`
}

type entry struct {
	Path                string            `json:"path,omitempty"`
	PathBase64          string            `json:"path_base64,omitempty"`
	Kind                string            `json:"kind"`
	Mode                uint32            `json:"mode"`
	UID                 uint32            `json:"uid"`
	GID                 uint32            `json:"gid"`
	MtimeSeconds        int64             `json:"mtime_seconds"`
	MtimeNanos          int64             `json:"mtime_nanos"`
	Size                *int64            `json:"size,omitempty"`
	SHA256              string            `json:"sha256,omitempty"`
	Target              string            `json:"target,omitempty"`
	TargetBase64        string            `json:"target_base64,omitempty"`
	HardlinkGroup       string            `json:"hardlink_group,omitempty"`
	HardlinkGroupBase64 string            `json:"hardlink_group_base64,omitempty"`
	Xattrs              map[string][]byte `json:"xattrs,omitempty"`
	XattrsBase64        map[string][]byte `json:"xattrs_base64,omitempty"`
}

type inode struct {
	device uint64
	number uint64
}

func main() {
	if err := run(os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func run(args []string) error {
	if len(args) >= 2 {
		switch args[0] {
		case "snapshot":
			return isolatedSnapshot(os.Stdout, args[1:])
		case "generate", "check":
			if len(args) == 2 {
				return fixtures(args[1], args[0] == "check")
			}
		case "worker":
			if len(args) == 3 {
				count, err := strconv.Atoi(args[2])
				if err == nil && count > 0 {
					return applyAndList(args[1], count)
				}
			}
		}
	}
	return errors.New("usage: reference snapshot LAYER.tar... | generate DIRECTORY | check DIRECTORY")
}

func isolatedSnapshot(output io.Writer, paths []string) error {
	root, err := os.MkdirTemp("", "containerd-root-")
	if err != nil {
		return err
	}
	defer os.Remove(root)

	executable, err := os.Executable()
	if err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	command := exec.CommandContext(ctx, executable, "worker", root, strconv.Itoa(len(paths)))
	command.Env = []string{}
	command.Stdout = output
	command.Stderr = os.Stderr
	command.SysProcAttr = &syscall.SysProcAttr{
		Cloneflags: syscall.CLONE_NEWUSER | syscall.CLONE_NEWNS | syscall.CLONE_NEWPID |
			syscall.CLONE_NEWNET | syscall.CLONE_NEWIPC | syscall.CLONE_NEWUTS,
		UidMappings: []syscall.SysProcIDMap{{ContainerID: 0, HostID: os.Geteuid(), Size: 1}},
		GidMappings: []syscall.SysProcIDMap{{ContainerID: 0, HostID: os.Getegid(), Size: 1}},
	}
	for _, path := range paths {
		layer, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NONBLOCK, 0)
		if err != nil {
			return err
		}
		defer layer.Close()
		info, err := layer.Stat()
		if err != nil {
			return err
		}
		if !info.Mode().IsRegular() {
			return fmt.Errorf("layer %q is not a regular file", path)
		}
		command.ExtraFiles = append(command.ExtraFiles, layer)
	}
	if err := command.Run(); err != nil {
		if ctx.Err() != nil {
			return fmt.Errorf("isolated reference worker: %w", ctx.Err())
		}
		return fmt.Errorf("isolated reference worker (Linux user/mount/PID/network namespaces required): %w", err)
	}
	return nil
}

func applyAndList(root string, layerCount int) error {
	if os.Getpid() != 1 || !userns.RunningInUserNS() || os.Geteuid() != 0 {
		return errors.New("reference worker requires a root-mapped user namespace and a private PID namespace")
	}
	if err := unix.Mount("", "/", "", unix.MS_REC|unix.MS_PRIVATE, ""); err != nil {
		return fmt.Errorf("make mounts private: %w", err)
	}
	if err := unix.Mount("tmpfs", root, "tmpfs", unix.MS_NODEV|unix.MS_NOSUID|unix.MS_NOEXEC,
		"mode=0755,size=256m,nr_inodes=65536"); err != nil {
		return fmt.Errorf("mount disposable rootfs: %w", err)
	}
	if err := unix.Chroot(root); err != nil {
		return fmt.Errorf("chroot: %w", err)
	}
	if err := os.Chdir("/"); err != nil {
		return err
	}
	unix.Umask(0022)
	for index := 0; index < layerCount; index++ {
		layer := os.NewFile(uintptr(3+index), fmt.Sprintf("layer-%d", index))
		if layer == nil {
			return fmt.Errorf("layer %d: missing input descriptor", index)
		}
		_, applyErr := archive.Apply(context.Background(), "/", layer)
		if err := errors.Join(applyErr, layer.Close()); err != nil {
			return fmt.Errorf("layer %d: %w", index, err)
		}
	}
	result, err := listRoot()
	if err != nil {
		return err
	}
	encoder := json.NewEncoder(os.Stdout)
	encoder.SetIndent("", "  ")
	return encoder.Encode(result)
}

func listRoot() (snapshot, error) {
	result := snapshot{Entries: []entry{}}
	var paths []string
	if err := filepath.WalkDir("/", func(path string, _ fs.DirEntry, err error) error {
		if err == nil && path != "/" {
			paths = append(paths, path)
		}
		return err
	}); err != nil {
		return result, err
	}
	sort.Strings(paths)
	groups := make(map[inode][]int)
	for _, path := range paths {
		var stat unix.Stat_t
		if err := unix.Lstat(path, &stat); err != nil {
			return result, fmt.Errorf("stat %q: %w", path, err)
		}
		item := entry{
			Mode:         stat.Mode & 07777,
			UID:          stat.Uid,
			GID:          stat.Gid,
			MtimeSeconds: int64(stat.Mtim.Sec),
			MtimeNanos:   int64(stat.Mtim.Nsec),
		}
		item.Path, item.PathBase64 = jsonBytes(path[1:])
		if err := item.readContent(path, &stat); err != nil {
			return result, fmt.Errorf("read %q: %w", path, err)
		}
		if err := item.readXattrs(path); err != nil {
			return result, fmt.Errorf("read xattrs of %q: %w", path, err)
		}
		if item.Kind != "directory" && stat.Nlink > 1 {
			key := inode{device: uint64(stat.Dev), number: stat.Ino}
			groups[key] = append(groups[key], len(result.Entries))
		}
		result.Entries = append(result.Entries, item)
	}
	for _, indexes := range groups {
		if len(indexes) > 1 {
			anchor := indexes[0]
			for _, index := range indexes[1:] {
				if pathKey(paths[index]) < pathKey(paths[anchor]) {
					anchor = index
				}
			}
			first := result.Entries[anchor]
			for _, index := range indexes {
				result.Entries[index].HardlinkGroup = first.Path
				result.Entries[index].HardlinkGroupBase64 = first.PathBase64
			}
		}
	}
	return result, nil
}

func pathKey(path string) string {
	return strings.ReplaceAll(path[1:], "/", "\x00")
}

func (item *entry) readContent(path string, stat *unix.Stat_t) error {
	switch stat.Mode & unix.S_IFMT {
	case unix.S_IFDIR:
		item.Kind = "directory"
	case unix.S_IFREG:
		item.Kind = "file"
		item.Size = &stat.Size
		file, err := os.Open(path)
		if err != nil {
			return err
		}
		digest := sha256.New()
		_, copyErr := io.Copy(digest, file)
		item.SHA256 = hex.EncodeToString(digest.Sum(nil))
		return errors.Join(copyErr, file.Close())
	case unix.S_IFLNK:
		item.Kind = "symlink"
		target, err := os.Readlink(path)
		if err != nil {
			return err
		}
		item.Target, item.TargetBase64 = jsonBytes(target)
	case unix.S_IFIFO:
		item.Kind = "fifo"
	default:
		return fmt.Errorf("unsupported entry type %#o", stat.Mode&unix.S_IFMT)
	}
	return nil
}

func (item *entry) readXattrs(path string) error {
	length, err := unix.Llistxattr(path, nil)
	if err != nil || length == 0 {
		return err
	}
	names := make([]byte, length)
	length, err = unix.Llistxattr(path, names)
	if err != nil {
		return err
	}
	for _, name := range strings.Split(strings.TrimSuffix(string(names[:length]), "\x00"), "\x00") {
		length, err := unix.Lgetxattr(path, name, nil)
		if err != nil {
			return err
		}
		value := make([]byte, length)
		length, err = unix.Lgetxattr(path, name, value)
		if err != nil {
			return err
		}
		if utf8.ValidString(name) {
			if item.Xattrs == nil {
				item.Xattrs = make(map[string][]byte)
			}
			item.Xattrs[name] = value[:length]
		} else {
			if item.XattrsBase64 == nil {
				item.XattrsBase64 = make(map[string][]byte)
			}
			item.XattrsBase64[base64.StdEncoding.EncodeToString([]byte(name))] = value[:length]
		}
	}
	return nil
}

func jsonBytes(value string) (text, encoded string) {
	if utf8.ValidString(value) {
		return value, ""
	}
	return "", base64.StdEncoding.EncodeToString([]byte(value))
}
