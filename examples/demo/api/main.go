// A tiny HTTP service: answers with its version, the replica serving it, and a visit count kept in /data.
package main

import (
	"fmt"
	"net/http"
	"os"
	"strings"
	"sync"
)

const version = "v1"

var mu sync.Mutex

func main() {
	host, _ := os.Hostname()
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		// O_APPEND writes are atomic, so replicas sharing the volume don't lose visits.
		if f, err := os.OpenFile("/data/visits.log", os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644); err == nil {
			fmt.Fprintln(f, host)
			f.Close()
		}
		log, _ := os.ReadFile("/data/visits.log")
		fmt.Fprintf(w, "%s %s from %s, visits=%d\n", os.Getenv("GREETING"), version, host, strings.Count(string(log), "\n"))
	})
	fmt.Println("api", version, "listening on :8080 as", host)
	if err := http.ListenAndServe(":8080", nil); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
