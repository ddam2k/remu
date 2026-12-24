package main

import (
	_ "embed"
	"fmt"
	"html/template"
	"log"
	"net/http"
	"strconv"
	"time"
)

//go:embed node_modules/htmx.org/dist/htmx.min.js
var htmx string

//go:embed index.html
var index string

var page = template.Must(template.New("index").Parse(index))

func change(w http.ResponseWriter, r *http.Request) {
	value, err := strconv.ParseInt(r.PostFormValue("value"), 10, 32)
	if err != nil {
		http.Error(w, "Invalid value", http.StatusBadRequest)
		return
	}
	switch r.PostFormValue("action") {
	case "plus":
		value++
	case "minus":
		value--
	default:
		http.Error(w, "Invalid action", http.StatusBadRequest)
		return
	}
	if value < -2147483648 || value > 2147483647 {
		http.Error(w, "Value out of range", http.StatusBadRequest)
		return
	}
	name := "index"
	if r.Header.Get("HX-Request") == "true" {
		name = "counter"
	}
	w.Header().Set("Cache-Control", "no-store")
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	if err := page.ExecuteTemplate(w, name, value); err != nil {
		log.Print(err)
	}
}

func main() {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /{$}", func(w http.ResponseWriter, r *http.Request) {
		if err := page.Execute(w, 0); err != nil {
			log.Print(err)
		}
	})
	mux.HandleFunc("GET /htmx.min.js", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/javascript; charset=utf-8")
		fmt.Fprint(w, htmx)
	})
	mux.HandleFunc("POST /change", change)
	server := &http.Server{Addr: ":8080", Handler: mux, ReadTimeout: 5 * time.Second, WriteTimeout: 10 * time.Second}
	log.Print("plus listening on :8080")
	log.Fatal(server.ListenAndServe())
}
