// A tiny HTTP service: answers with its version, the replica serving it, and a visit count kept in redis,
// which it reaches by service name (`cache`) on the project network.
package main

import (
	"bufio"
	"fmt"
	"net"
	"net/http"
	"os"
	"strings"
	"time"
)

const version = "v1"

// incr runs INCR on redis with the plain-text protocol: one line out, ":<n>" back.
func incr(key string) (string, error) {
	c, err := net.DialTimeout("tcp", "cache:6379", time.Second)
	if err != nil {
		return "", err
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(time.Second))
	fmt.Fprintf(c, "INCR %s\r\n", key)
	line, err := bufio.NewReader(c).ReadString('\n')
	if err != nil || !strings.HasPrefix(line, ":") {
		return "", fmt.Errorf("redis said %q: %v", line, err)
	}
	return strings.TrimSpace(line[1:]), nil
}

func main() {
	host, _ := os.Hostname()
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		n, err := incr("visits")
		if err != nil {
			http.Error(w, "cache: "+err.Error(), http.StatusServiceUnavailable)
			return
		}
		fmt.Fprintf(w, "%s %s from %s, visits=%s\n", os.Getenv("GREETING"), version, host, n)
	})
	fmt.Println("api", version, "listening on :8080 as", host)
	if err := http.ListenAndServe(":8080", nil); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
