// A small JSON API: / says which replica answered, /work costs some CPU.
package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"log"
	"net/http"
	"os"
	"sync/atomic"
)

func main() {
	host, _ := os.Hostname()
	var served atomic.Int64
	answer := func(w http.ResponseWriter, hash string) {
		w.Header().Set("Content-Type", "application/json")
		json.NewEncoder(w).Encode(map[string]any{"replica": host, "served": served.Add(1), "hash": hash})
	}
	http.HandleFunc("GET /{$}", func(w http.ResponseWriter, r *http.Request) { answer(w, "") })
	http.HandleFunc("GET /health", func(w http.ResponseWriter, r *http.Request) {})
	http.HandleFunc("GET /work", func(w http.ResponseWriter, r *http.Request) {
		sum := sha256.Sum256([]byte("forge"))
		for range 5000 {
			sum = sha256.Sum256(sum[:])
		}
		answer(w, hex.EncodeToString(sum[:]))
	})
	log.Println("listening on :8080 as", host)
	log.Fatal(http.ListenAndServe(":8080", nil))
}
