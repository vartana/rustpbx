package main

import (
	"crypto/aes"
	"crypto/cipher"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"errors"
	"flag"
	"io"
	"log"
	"net/http"
	"os"
	"strings"
	"time"
)

type request struct {
	Op    string   `json:"op"`
	Scope string   `json:"scope"`
	Items []string `json:"items"`
}

func loadKey(path string, initialize bool) ([]byte, error) {
	key, err := os.ReadFile(path)
	if errors.Is(err, os.ErrNotExist) && initialize {
		key = make([]byte, 32)
		if _, err = rand.Read(key); err != nil {
			return nil, err
		}
		file, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0600)
		if err != nil {
			return nil, err
		}
		defer file.Close()
		if _, err = file.Write(key); err != nil {
			return nil, err
		}
		if err = file.Sync(); err != nil {
			return nil, err
		}
	} else if err != nil {
		return nil, err
	}
	if len(key) != 32 {
		return nil, errors.New("cipher master key must contain exactly 32 bytes")
	}
	return key, nil
}

func scopedCipher(master []byte, scope string) cipher.AEAD {
	derivation := hmac.New(sha256.New, master)
	derivation.Write([]byte("rustpbx field cipher v1:" + scope))
	block, _ := aes.NewCipher(derivation.Sum(nil))
	mode, _ := cipher.NewGCM(block)
	return mode
}

func transform(mode cipher.AEAD, op, scope, value string) (string, error) {
	if value == "" {
		return value, nil
	}
	prefix := "e1." + scope + "."
	if op == "enc" {
		nonce := make([]byte, mode.NonceSize())
		if _, err := rand.Read(nonce); err != nil {
			return "", err
		}
		sealed := mode.Seal(nonce, nonce, []byte(value), []byte(prefix))
		return prefix + base64.RawURLEncoding.EncodeToString(sealed), nil
	}
	encoded, ok := strings.CutPrefix(value, prefix)
	if !ok {
		return value, nil
	}
	sealed, err := base64.RawURLEncoding.DecodeString(encoded)
	if err != nil || len(sealed) < mode.NonceSize()+mode.Overhead() {
		return value, nil
	}
	nonce, sealed := sealed[:mode.NonceSize()], sealed[mode.NonceSize():]
	plain, err := mode.Open(nil, nonce, sealed, []byte(prefix))
	if err != nil {
		return value, nil
	}
	return string(plain), nil
}

func serve(master []byte) http.Handler {
	scopes := map[string]cipher.AEAD{}
	for _, scope := range []string{"cdr", "cfg", "cred"} {
		scopes[scope] = scopedCipher(master, scope)
	}
	mux := http.NewServeMux()
	mux.HandleFunc("GET /health", func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusNoContent)
	})
	mux.HandleFunc("POST /cipher", func(w http.ResponseWriter, r *http.Request) {
		decoder := json.NewDecoder(http.MaxBytesReader(w, r.Body, 4<<20))
		var input request
		if err := decoder.Decode(&input); err != nil || decoder.Decode(new(any)) != io.EOF {
			http.Error(w, "invalid request", http.StatusBadRequest)
			return
		}
		mode := scopes[input.Scope]
		if mode == nil || (input.Op != "enc" && input.Op != "dec") || input.Items == nil {
			http.Error(w, "invalid operation, scope, or items", http.StatusBadRequest)
			return
		}
		items := make([]string, len(input.Items))
		for index, value := range input.Items {
			result, err := transform(mode, input.Op, input.Scope, value)
			if err != nil {
				http.Error(w, "encryption failed", http.StatusInternalServerError)
				return
			}
			items[index] = result
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string][]string{"items": items})
	})
	return mux
}

func main() {
	keyPath := flag.String("key", "/cipher-key/master.key", "persistent key file")
	initialize := flag.Bool("init-key", false, "initialize the key on first deployment only")
	check := flag.Bool("check", false, "wait for the private cipher health endpoint")
	flag.Parse()
	if *check {
		client := http.Client{Timeout: 250 * time.Millisecond}
		for i := 0; i < 30; i++ {
			resp, err := client.Get("http://127.0.0.1:18765/health")
			if err == nil {
				resp.Body.Close()
				if resp.StatusCode == http.StatusNoContent {
					return
				}
			}
			time.Sleep(100 * time.Millisecond)
		}
		log.Fatal("private cipher endpoint did not become healthy")
	}
	master, err := loadKey(*keyPath, *initialize)
	if err != nil {
		log.Fatal(err)
	}
	server := http.Server{
		Addr: "127.0.0.1:18765", Handler: serve(master),
		ReadHeaderTimeout: time.Second, ReadTimeout: 3 * time.Second,
		WriteTimeout: 3 * time.Second, IdleTimeout: 10 * time.Second,
	}
	log.Fatal(server.ListenAndServe())
}
