package main

import (
	"context"
	"net/http"
	"strconv"
	"sync"
	"time"
)

// longestRetryAfter is the most a registry's Retry-After is taken at: a
// longer one is read as this, so that no disk waits on a word for hours.
const longestRetryAfter = time.Hour

// retryAfter is what a registry said, as it answered that it is busy, of
// how long to wait before it is asked again: the longest it said in one
// question, nothing when it said none.
type retryAfter struct {
	mu    sync.Mutex
	after time.Duration
}

func (r *retryAfter) note(after time.Duration) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if after > r.after {
		r.after = after
	}
}

func (r *retryAfter) said() time.Duration {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.after
}

type retryAfterKey struct{}

// withRetryAfter is ctx carrying r: what [notingRetryAfter] notes a busy
// answer's Retry-After into.
func withRetryAfter(ctx context.Context, r *retryAfter) context.Context {
	return context.WithValue(ctx, retryAfterKey{}, r)
}

// notingRetryAfter is a transport that notes the Retry-After of a busy
// answer (429 or 503) into the retryAfter its request's context carries;
// a request whose context carries none goes as it would.
type notingRetryAfter struct{ inner http.RoundTripper }

func (n notingRetryAfter) RoundTrip(request *http.Request) (*http.Response, error) {
	response, err := n.inner.RoundTrip(request)
	if err != nil || response == nil {
		return response, err
	}
	if response.StatusCode != http.StatusTooManyRequests && response.StatusCode != http.StatusServiceUnavailable {
		return response, err
	}
	noted, ok := request.Context().Value(retryAfterKey{}).(*retryAfter)
	if !ok {
		return response, err
	}
	if after, said := retryAfterOf(response.Header.Get("Retry-After"), time.Now()); said {
		noted.note(after)
	}
	return response, err
}

// retryAfterOf reads a Retry-After header: seconds, or an HTTP date, as
// a time from `now`; at most [longestRetryAfter], never below 0.
func retryAfterOf(header string, now time.Time) (time.Duration, bool) {
	if header == "" {
		return 0, false
	}
	var after time.Duration
	if seconds, err := strconv.ParseInt(header, 10, 64); err == nil {
		after = time.Duration(min(seconds, int64(longestRetryAfter/time.Second))) * time.Second
	} else if at, err := http.ParseTime(header); err == nil {
		after = at.Sub(now)
	} else {
		return 0, false
	}
	return min(max(after, 0), longestRetryAfter), true
}
