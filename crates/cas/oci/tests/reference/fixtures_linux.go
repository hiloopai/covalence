// Copyright The containerd Authors.
// SPDX-License-Identifier: Apache-2.0
//
// Covalence adapted containerd archive test cases into ordered Linux TAR
// fixtures with fixed timestamps, explicit parents, and numeric ownership.

package main

import (
	"archive/tar"
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"
)

const fixtureTime = 1700000000

type tarEntry struct {
	header tar.Header
	data   string
}

type fixture struct {
	name     string
	upstream string
	layers   [][]tarEntry
}

type manifest struct {
	Format    int             `json:"format"`
	Reference referencePin    `json:"reference"`
	Fixtures  []fixtureRecord `json:"fixtures"`
}

type referencePin struct {
	Repository string `json:"repository"`
	Commit     string `json:"commit"`
	Go         string `json:"go"`
	License    string `json:"license"`
}

type fixtureRecord struct {
	Name     string   `json:"name"`
	Upstream string   `json:"upstream,omitempty"`
	Layers   []string `json:"layers"`
	Expected string   `json:"expected,omitempty"`
}

var suite = []fixture{
	{
		name:     "unpack",
		upstream: "tar_test.go:TestUnpack/baseApplier",
		layers: [][]tarEntry{{
			dir("etc", 0755), file("etc/hosts", "127.0.0.1 localhost", 0644),
			hardlink("etc/hosts.allow", "etc/hosts", 0644),
			dir("usr", 0755), dir("usr/local", 0755), dir("usr/local/lib", 0755),
			file("usr/local/lib/libnothing.so", "\x00\x00", 0755),
			symlink("usr/local/lib/libnothing.so.2", "libnothing.so"),
			dir("home", 0755), dir("home/derek", 0700),
		}},
	},
	{
		name:     "hardlink-parent-inclusion",
		upstream: "tar_test.go:TestDiffTar/HardlinkParentInclusion",
		layers: [][]tarEntry{
			{
				dir("d1", 0755), file("d1/f1", "link me", 0644),
				dir("d2", 0755), file("d2/f1", "link me", 0644),
				dir("d3", 0755), dir("d4", 0755), file("d4/f1", "link me", 0644),
				dir("d5", 0755), file("d5/f1", "link me", 0644),
				dir("d6", 0755), hardlink("d6/l1", "d1/f1", 0644), hardlink("d6/l2", "d5/f1", 0644),
			},
			{
				dir("d2", 0755), file("d2/l1", "link me", 0644),
				dir("d1", 0755), hardlink("d1/f1", "d2/l1", 0644),
				dir("d3", 0755), file("d3/l1", "link me", 0644),
				dir("d4", 0755), hardlink("d4/f1", "d3/l1", 0644),
				dir("d6", 0755), whiteout("d6/.wh.l1"), whiteout("d6/.wh.l2"),
			},
		},
	},
	{
		name:     "whiteout-includes-parents",
		upstream: "tar_test.go:TestDiffTar/WhiteoutIncludesParents",
		layers: [][]tarEntry{
			{
				dir("d1", 0755), file("d1/f1", "content", 0644),
				dir("d2", 0755), file("d2/f1", "content", 0644), file("d2/f2", "content", 0644),
				dir("d3", 0755), file("d3/f1", "content", 0644),
				dir("d4", 0755), file("d4/f1", "content", 0644),
				dir("d5", 0755), file("d5/f1", "content", 0644),
			},
			{
				dir("d1", 0755), whiteout("d1/.wh.f1"),
				dir("d2", 0755), whiteout("d2/.wh.f1"), file("d2/f2", "content", 0777),
				dir("d3", 0755), whiteout("d3/.wh.f1"), file("d3/f2", "content", 0644),
				dir("d4", 0755), file("d4/f0", "content", 0644), whiteout("d4/.wh.f1"),
				whiteout(".wh.d5"),
			},
		},
	},
	{
		name:     "directory-permission",
		upstream: "tar_test.go:TestDiffTar/UpdateDirectoryPermission",
		layers: [][]tarEntry{
			{dir("d1", 0755), dir("d2", 0770)},
			{dir("d1", 0777), dir("d1/d", 0700), dir("d2", 0770), file("d2/f", "ok", 0644)},
		},
	},
	{
		name:     "directory-replaces-symlink",
		upstream: "tar_test.go:TestBreakouts/DirectoryOverrideSymlink",
		layers: [][]tarEntry{
			{dir("etc", 0755), file("etc/passwd", "inside", 0644), symlink("localetc", "/etc")},
			{dir("localetc", 0755), hardlink("localetc/localpasswd", "etc/passwd", 0644)},
		},
	},
	{
		name:     "user-xattr",
		upstream: "tar_test.go:TestTarWithXattr/WithXattrsUser",
		layers: [][]tarEntry{{
			{
				header: tar.Header{
					Name:       "file",
					Typeflag:   tar.TypeReg,
					Mode:       0755,
					Format:     tar.FormatPAX,
					ModTime:    time.Unix(fixtureTime, 123456789),
					PAXRecords: map[string]string{"SCHILY.xattr.user.key": "value"},
				},
			},
		}},
	},
	{
		name: "opaque-directory",
		layers: [][]tarEntry{
			{
				dir("opaque", 0755), file("opaque/lower", "remove me", 0644),
				dir("opaque/nested", 0750), file("opaque/nested/lower", "remove me too", 0644),
				dir("opaque/other", 0755), file("opaque/other/lower", "remove the subtree", 0644),
				file("outside", "untouched", 0644),
			},
			{
				dir("opaque", 0711), dir("opaque/nested", 0751),
				file("opaque/nested/before", "upper before marker", 0640),
				whiteout("opaque/.wh..wh..opq"), file("opaque/after", "upper after marker", 0600),
			},
		},
	},
	{
		name: "byte-names",
		layers: [][]tarEntry{
			{
				dir("bytes", 0755), dir("bytes/\xff-dir", 0755),
				file("bytes/\xff-dir/name", "byte path", 0644),
			},
			{
				dir("bytes", 0755), hardlink("bytes/\xff-dir.name", "bytes/\xff-dir/name", 0644),
				symlink("bytes/target", "\xff-dir/name"),
			},
		},
	},
}

func dir(name string, mode int64) tarEntry {
	return tarEntry{header: tar.Header{Name: name + "/", Typeflag: tar.TypeDir, Mode: mode}}
}

func file(name, data string, mode int64) tarEntry {
	return tarEntry{header: tar.Header{Name: name, Typeflag: tar.TypeReg, Mode: mode}, data: data}
}

func hardlink(name, target string, mode int64) tarEntry {
	return tarEntry{header: tar.Header{Name: name, Linkname: target, Typeflag: tar.TypeLink, Mode: mode}}
}

func symlink(name, target string) tarEntry {
	return tarEntry{header: tar.Header{Name: name, Linkname: target, Typeflag: tar.TypeSymlink, Mode: 0777}}
}

func whiteout(name string) tarEntry {
	return file(name, "", 0)
}

func layerTar(entries []tarEntry) ([]byte, error) {
	var result bytes.Buffer
	writer := tar.NewWriter(&result)
	for _, entry := range entries {
		header := entry.header
		if header.ModTime.IsZero() {
			header.ModTime = time.Unix(fixtureTime, 0)
		}
		if header.Format == tar.FormatUnknown {
			header.Format = tar.FormatGNU
		}
		header.Size = int64(len(entry.data))
		if err := writer.WriteHeader(&header); err != nil {
			return nil, err
		}
		if _, err := writer.Write([]byte(entry.data)); err != nil {
			return nil, err
		}
	}
	if err := writer.Close(); err != nil {
		return nil, err
	}
	return result.Bytes(), nil
}

func fixtures(destination string, check bool) error {
	stage, err := os.MkdirTemp("", "containerd-fixtures-")
	if err != nil {
		return err
	}
	defer os.RemoveAll(stage)
	index := manifest{
		Format: 1,
		Reference: referencePin{
			Repository: "https://github.com/containerd/containerd.git",
			Commit:     "207ad711eabd375a01713109a8a197d197ff6542",
			Go:         "go1.23.2",
			License:    "Apache-2.0",
		},
	}
	for _, test := range suite {
		record := fixtureRecord{Name: test.name, Upstream: test.upstream}
		var layers []string
		for number, entries := range test.layers {
			name := fmt.Sprintf("%s/layer-%d.tar", test.name, number)
			data, err := layerTar(entries)
			if err != nil {
				return fmt.Errorf("write %s: %w", name, err)
			}
			layer := filepath.Join(stage, name)
			if err := writeFixture(layer, data, false); err != nil {
				return err
			}
			if err := writeFixture(filepath.Join(destination, name), data, check); err != nil {
				return err
			}
			record.Layers = append(record.Layers, name)
			layers = append(layers, layer)
		}
		var expected bytes.Buffer
		if err := isolatedSnapshot(&expected, layers); err != nil {
			return fmt.Errorf("%s: %w", test.name, err)
		}
		record.Expected = test.name + "/expected.json"
		if err := writeFixture(filepath.Join(destination, record.Expected), expected.Bytes(), check); err != nil {
			return err
		}
		index.Fixtures = append(index.Fixtures, record)
	}
	var data strings.Builder
	encoder := json.NewEncoder(&data)
	encoder.SetIndent("", "  ")
	if err := encoder.Encode(index); err != nil {
		return err
	}
	return writeFixture(filepath.Join(destination, "manifest.json"), []byte(data.String()), check)
}

func writeFixture(path string, data []byte, check bool) error {
	if check {
		existing, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		if !bytes.Equal(existing, data) {
			return fmt.Errorf("fixture differs: %s", path)
		}
		return nil
	}
	if err := os.MkdirAll(filepath.Dir(path), 0755); err != nil {
		return err
	}
	return os.WriteFile(path, data, 0644)
}
