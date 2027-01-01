package main

import (
	"context"
	"crypto/sha256"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"
)

// blobNamed is a digest of its own for each of the test's blobs.
func blobNamed(name string) string {
	return fmt.Sprintf("sha256:%x", sha256.Sum256([]byte(name)))
}

// A blob's 200 answer is noted whole, under the digest the registry's own
// path names, when it ends by its length or its last chunk, also behind a
// redirect to a store whose own path holds "/blobs/"; one ended by its
// connection's close, and a redirect's own body, are not.
func TestABlobsAnswerIsNotedWholeOnlyWhenItsFramingSaysSo(t *testing.T) {
	const store = "/docker/registry/v2/blobs/sha256/ab/abcd/data"
	blob := func(name string) string { return "/v2/r/blobs/" + blobNamed(name) }
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case blob("length"), store:
			w.Header().Set("Content-Length", "5")
			_, _ = w.Write([]byte("hello"))
		case blob("chunked"):
			_, _ = w.Write([]byte("hel"))
			w.(http.Flusher).Flush()
			_, _ = w.Write([]byte("lo"))
		case blob("closing"):
			hijacked, _, err := w.(http.Hijacker).Hijack()
			if err != nil {
				t.Error(err)
				return
			}
			_, _ = hijacked.Write([]byte("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nhello"))
			hijacked.Close()
		case blob("in a store"):
			http.Redirect(w, r, store, http.StatusTemporaryRedirect)
		case blob("moved to one closing"):
			http.Redirect(w, r, blob("closing"), http.StatusTemporaryRedirect)
		}
	}))
	defer server.Close()
	for name, whole := range map[string]bool{
		"length":               true,
		"chunked":              true,
		"closing":              false,
		"in a store":           true,
		"moved to one closing": false,
	} {
		noted := &ends{}
		request, err := http.NewRequestWithContext(withEnds(context.Background(), noted), http.MethodGet, server.URL+blob(name), nil)
		if err != nil {
			t.Fatal(err)
		}
		answer, err := (&http.Client{Transport: notingEnds{http.DefaultTransport}}).Do(request)
		if err != nil {
			t.Fatal(err)
		}
		if body, err := io.ReadAll(answer.Body); err != nil || string(body) != "hello" {
			t.Fatalf("%s: %q, %v", name, body, err)
		}
		answer.Body.Close()
		if noted.endedWhole(blobNamed(name)) != whole {
			t.Errorf("%s: noted whole %v, want %v", name, noted.endedWhole(blobNamed(name)), whole)
		}
	}
}
