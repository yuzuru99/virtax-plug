package main

import (
	"testing"
	"time"
)

func TestARetryAfterIsReadAsSecondsOrADateAndKeptWithinAnHour(t *testing.T) {
	now := time.Date(2026, 12, 30, 12, 0, 0, 0, time.UTC)
	for _, c := range []struct {
		header string
		after  time.Duration
		said   bool
	}{
		{"", 0, false},
		{"soon", 0, false},
		{"7", 7 * time.Second, true},
		{"0", 0, true},
		{"-5", 0, true},
		{"7200", time.Hour, true},
		{"9999999999999", time.Hour, true},
		{"9223372037", time.Hour, true},
		{"Wed, 30 Dec 2026 12:00:30 GMT", 30 * time.Second, true},
		{"Wed, 30 Dec 2026 11:00:00 GMT", 0, true},
		{"Thu, 31 Dec 2026 12:00:00 GMT", time.Hour, true},
	} {
		after, said := retryAfterOf(c.header, now)
		if after != c.after || said != c.said {
			t.Errorf("%q: %v %v, not %v %v", c.header, after, said, c.after, c.said)
		}
	}
}
