package main

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"errors"
	"io"
	"strings"
	"syscall"
	"testing"

	v1 "github.com/google/go-containerregistry/pkg/v1"
	"github.com/google/go-containerregistry/pkg/v1/partial"
	"github.com/google/go-containerregistry/pkg/v1/types"
	"github.com/klauspost/compress/zstd"
)

// A layer's read past the most its image may unpack to gives on only the
// bytes within it, with the error: nothing past the most goes on toward the
// disk.
func TestAReadPastTheMostGivesOnlyTheBytesWithinIt(t *testing.T) {
	found := &checks{most: 60}
	r := &checkedReader{
		from:  io.NopCloser(bytes.NewReader(make([]byte, 100))),
		hash:  sha256.New(),
		layer: &checkedLayer{checks: found},
	}
	n, err := r.Read(make([]byte, 100))
	if err == nil {
		t.Fatal("a read past the most is not refused")
	}
	if n != 60 {
		t.Fatalf("the read gives on %d bytes, past the most of 60", n)
	}
	if n, err := r.Read(make([]byte, 100)); n != 0 || err == nil {
		t.Fatalf("a read after the most gives %d bytes and %v", n, err)
	}
}

// compressedLayer is a layer of `sent`, said by its manifest to be `size`
// bytes, whose download ends with `end` once `sent` is read.
type compressedLayer struct {
	sent []byte
	size int64
	end  error
	kind types.MediaType
}

func (c *compressedLayer) Digest() (v1.Hash, error) {
	return v1.Hash{Algorithm: "sha256", Hex: strings.Repeat("0", 64)}, nil
}

func (c *compressedLayer) Compressed() (io.ReadCloser, error) {
	return io.NopCloser(io.MultiReader(bytes.NewReader(c.sent), &failing{c.end})), nil
}

func (c *compressedLayer) Size() (int64, error) { return c.size, nil }

func (c *compressedLayer) MediaType() (types.MediaType, error) { return c.kind, nil }

type failing struct{ err error }

func (f *failing) Read([]byte) (int, error) { return 0, f.err }

// A tar of one file of noise, and its bytes gzipped and zstd'ed.
func packed(t *testing.T) (tarred []byte, each map[types.MediaType][]byte) {
	t.Helper()
	noise := make([]byte, 256<<10)
	for at := range noise {
		noise[at] = byte(uint64(at) * 0x9e3779b97f4a7c15 >> 56)
	}
	var tarBytes bytes.Buffer
	files := tar.NewWriter(&tarBytes)
	if err := files.WriteHeader(&tar.Header{Name: "hello", Mode: 0o644, Size: int64(len(noise)), Typeflag: tar.TypeReg}); err != nil {
		t.Fatal(err)
	}
	if _, err := files.Write(noise); err != nil {
		t.Fatal(err)
	}
	if err := files.Close(); err != nil {
		t.Fatal(err)
	}
	var gzipped bytes.Buffer
	zipping := gzip.NewWriter(&gzipped)
	if _, err := zipping.Write(tarBytes.Bytes()); err != nil {
		t.Fatal(err)
	}
	if err := zipping.Close(); err != nil {
		t.Fatal(err)
	}
	encoder, err := zstd.NewWriter(nil)
	if err != nil {
		t.Fatal(err)
	}
	return tarBytes.Bytes(), map[types.MediaType][]byte{
		types.OCIUncompressedLayer: tarBytes.Bytes(),
		types.DockerLayer:          gzipped.Bytes(),
		types.OCILayerZStd:         encoder.EncodeAll(tarBytes.Bytes(), nil),
	}
}

// read reads the layer of `sent` as the merge does, through its checks:
// what stopped it.
func read(t *testing.T, sent []byte, size int64, end error, kind types.MediaType) error {
	t.Helper()
	inner, err := partial.CompressedToLayer(&compressedLayer{sent: sent, size: size, end: end, kind: kind})
	if err != nil {
		t.Fatal(err)
	}
	layer := &checkedLayer{Layer: inner, checks: &checks{}}
	from, err := layer.Uncompressed()
	if err != nil {
		return err
	}
	defer from.Close()
	files := tar.NewReader(from)
	for {
		if _, err := files.Next(); err != nil {
			return err
		}
		if _, err := io.Copy(io.Discard, files); err != nil {
			return err
		}
	}
}

// A layer whose download stops half way is passing, however it is packed
// and however the transport says it stopped; one that came whole and stops
// short inside its gzip, zstd or tar is not.
func TestALayerCutOnTheWireIsPassingAndOneWholeThatStopsShortIsNot(t *testing.T) {
	_, each := packed(t)
	for kind, whole := range each {
		half := whole[:len(whole)/2]
		for _, end := range []error{io.ErrUnexpectedEOF, syscall.ECONNRESET, errors.New("error verifying size")} {
			err := read(t, half, int64(len(whole)), end, kind)
			var cut *cutLayer
			if !errors.As(err, &cut) || !passing(err) {
				t.Errorf("%s cut with %v: %v is not passing", kind, end, err)
			}
		}
		if err := read(t, half, int64(len(half)), io.EOF, kind); err == nil || passing(err) {
			t.Errorf("%s sent whole and stopping short: %v is passing", kind, err)
		}
	}
}
