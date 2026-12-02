// Command context-vectors turns the hand-written cases.json into the golden
// corpus.json used by crates/ferrobase-template/tests/context_vectors.rs.
//
// The program deliberately depends only on the Go standard library: the
// reference implementation is stdlib html/template itself, so every expected
// value in the corpus is what Go actually emits (or the escape ErrorCode it
// reports).
//
// Usage, from this directory:
//
//	go run .            # verify corpus.json is up to date
//	go run . -write     # regenerate corpus.json from cases.json
//
// A case is a template plus JSON-compatible data. The only data extension is
// {"__html__": "..."} which maps to template.HTML, mirroring Value::Html in the
// Rust harness. Each case must either render successfully or fail with an
// html/template escape error; parse errors and other failures abort the run.
package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"html/template"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"sort"
)

const (
	casesFile  = "cases.json"
	corpusFile = "corpus.json"
)

type inputFile struct {
	GoVersion string   `json:"go_version"`
	Generator string   `json:"generator"`
	Cases     []caseIn `json:"cases"`
}

type outputFile struct {
	GoVersion string    `json:"go_version"`
	Generator string    `json:"generator"`
	Cases     []caseOut `json:"cases"`
}

type caseIn struct {
	Name     string          `json:"name"`
	Category string          `json:"category"`
	Template string          `json:"template"`
	Data     json.RawMessage `json:"data"`
}

type caseOut struct {
	Name     string  `json:"name"`
	Category string  `json:"category"`
	Template string  `json:"template"`
	Data     any     `json:"data"`
	Expect   *expect `json:"expect"`
}

type expect struct {
	Output    *string `json:"output,omitempty"`
	ErrorCode string  `json:"error_code,omitempty"`
}

func main() {
	write := flag.Bool("write", false, "rewrite corpus.json from cases.json")
	flag.Parse()

	if err := run(*write); err != nil {
		fmt.Fprintln(os.Stderr, "context-vectors:", err)
		os.Exit(1)
	}
}

func run(write bool) error {
	base, err := sourceDir()
	if err != nil {
		return err
	}
	casesPath := filepath.Join(base, casesFile)
	corpusPath := filepath.Join(base, corpusFile)
	raw, err := os.ReadFile(casesPath)
	if err != nil {
		return err
	}
	var in inputFile
	if err := json.Unmarshal(raw, &in); err != nil {
		return fmt.Errorf("%s: %w", casesFile, err)
	}
	if len(in.Cases) == 0 {
		return fmt.Errorf("%s: no cases", casesFile)
	}
	if in.GoVersion != runtime.Version() {
		return fmt.Errorf("%s pins %s but this tool is running %s; update go_version deliberately before regenerating", casesFile, in.GoVersion, runtime.Version())
	}

	seen := make(map[string]bool, len(in.Cases))
	out := outputFile{
		GoVersion: runtime.Version(),
		Generator: caseFileGenerator,
		Cases:     make([]caseOut, 0, len(in.Cases)),
	}
	for _, c := range in.Cases {
		if c.Name == "" {
			return fmt.Errorf("%s: case with empty name", casesFile)
		}
		if seen[c.Name] {
			return fmt.Errorf("%s: duplicate case %q", casesFile, c.Name)
		}
		seen[c.Name] = true
		if c.Category == "" {
			return fmt.Errorf("%s: case %q has no category", casesFile, c.Name)
		}

		data, err := decodeData(c.Data)
		if err != nil {
			return fmt.Errorf("%s: case %q data: %w", casesFile, c.Name, err)
		}
		want, err := evaluate(c.Name, c.Template, data)
		if err != nil {
			return fmt.Errorf("%s: case %q: %w", casesFile, c.Name, err)
		}
		// Re-decode without the __html__ marker so the corpus stays plain
		// JSON; template.HTML is a generator-only concept.
		plain, err := decodePlain(c.Data)
		if err != nil {
			return fmt.Errorf("%s: case %q data: %w", casesFile, c.Name, err)
		}
		out.Cases = append(out.Cases, caseOut{
			Name:     c.Name,
			Category: c.Category,
			Template: c.Template,
			Data:     plain,
			Expect:   want,
		})
	}

	encoded, err := marshalCorpus(out)
	if err != nil {
		return err
	}

	if write {
		if err := os.WriteFile(corpusPath, encoded, 0o644); err != nil {
			return err
		}
		fmt.Printf("wrote %s (%d cases, Go %s)\n", corpusFile, len(out.Cases), runtime.Version())
		return nil
	}

	existing, err := os.ReadFile(corpusPath)
	if err != nil {
		return fmt.Errorf("read %s (run with -write to create it): %w", corpusFile, err)
	}
	var have outputFile
	dec := json.NewDecoder(bytes.NewReader(existing))
	dec.UseNumber()
	if err := dec.Decode(&have); err != nil {
		return fmt.Errorf("%s: %w", corpusFile, err)
	}
	return compare(have, out)
}

// caseFileGenerator is recorded in corpus.json so a stale corpus is obvious.
const caseFileGenerator = "tools/context-vectors/main.go"

// sourceDir locates the directory containing this source file so the tool works
// both from this directory and from the repository root.
func sourceDir() (string, error) {
	_, file, _, ok := runtime.Caller(0)
	if !ok {
		return "", fmt.Errorf("cannot locate context-vectors source directory")
	}
	return filepath.Dir(file), nil
}

func decodePlain(raw json.RawMessage) (any, error) {
	if len(raw) == 0 {
		return map[string]any{}, nil
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	var value any
	if err := dec.Decode(&value); err != nil {
		return nil, err
	}
	return value, nil
}

func decodeData(raw json.RawMessage) (any, error) {
	value, err := decodePlain(raw)
	if err != nil {
		return nil, err
	}
	return convertData(value), nil
}

// convertData maps the JSON data model onto values html/template understands.
// {"__html__": "..."} becomes template.HTML, the marker the Rust harness maps
// to Value::Html.
func convertData(value any) any {
	switch v := value.(type) {
	case map[string]any:
		if len(v) == 1 {
			if s, ok := v["__html__"].(string); ok {
				return template.HTML(s)
			}
		}
		for key, child := range v {
			v[key] = convertData(child)
		}
		return v
	case []any:
		for i, child := range v {
			v[i] = convertData(child)
		}
		return v
	case json.Number:
		if i, err := v.Int64(); err == nil {
			return i
		}
		if f, err := v.Float64(); err == nil {
			return f
		}
		return v.String()
	default:
		return value
	}
}

// evaluate executes one case and returns the golden expectation.
func evaluate(name, source string, data any) (*expect, error) {
	tmpl, err := template.New(name).Parse(source)
	if err != nil {
		return nil, fmt.Errorf("parse: %w", err)
	}
	var buf bytes.Buffer
	err = tmpl.Execute(&buf, data)
	if err == nil {
		output := buf.String()
		return &expect{Output: &output}, nil
	}

	var templateErr *template.Error
	if errors.As(err, &templateErr) {
		code, ok := errorCodeNames[templateErr.ErrorCode]
		if !ok {
			return nil, fmt.Errorf("unmapped escape error code %d: %w", templateErr.ErrorCode, err)
		}
		return &expect{ErrorCode: code}, nil
	}
	return nil, fmt.Errorf("execute: %w", err)
}

// errorCodeNames mirrors html/template's ErrorCode constants. Go 1.26 does not
// expose a String method for ErrorCode, so the names live here.
var errorCodeNames = map[template.ErrorCode]string{
	template.ErrAmbigContext:      "ErrAmbigContext",
	template.ErrBadHTML:           "ErrBadHTML",
	template.ErrBranchEnd:         "ErrBranchEnd",
	template.ErrEndContext:        "ErrEndContext",
	template.ErrNoSuchTemplate:    "ErrNoSuchTemplate",
	template.ErrOutputContext:     "ErrOutputContext",
	template.ErrPartialCharset:    "ErrPartialCharset",
	template.ErrPartialEscape:     "ErrPartialEscape",
	template.ErrRangeLoopReentry:  "ErrRangeLoopReentry",
	template.ErrSlashAmbig:        "ErrSlashAmbig",
	template.ErrPredefinedEscaper: "ErrPredefinedEscaper",
}

// marshalCorpus renders stable, diff-friendly JSON. HTML escaping is disabled
// so the corpus stays readable (<div>, &, ... are not \u003c escapes).
func marshalCorpus(file outputFile) ([]byte, error) {
	sort.SliceStable(file.Cases, func(i, j int) bool {
		if file.Cases[i].Category != file.Cases[j].Category {
			return file.Cases[i].Category < file.Cases[j].Category
		}
		return file.Cases[i].Name < file.Cases[j].Name
	})
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", "  ")
	if err := enc.Encode(file); err != nil {
		return nil, err
	}
	return buf.Bytes(), nil
}

func compare(have, want outputFile) error {
	if have.GoVersion != want.GoVersion {
		return fmt.Errorf("%s: go_version %q, want %q", corpusFile, have.GoVersion, want.GoVersion)
	}
	haveByName := make(map[string]caseOut, len(have.Cases))
	for _, c := range have.Cases {
		haveByName[c.Name] = c
	}
	var problems []string
	for _, wantCase := range want.Cases {
		haveCase, ok := haveByName[wantCase.Name]
		if !ok {
			problems = append(problems, wantCase.Name+": missing from corpus")
			continue
		}
		delete(haveByName, wantCase.Name)
		if haveCase.Category != wantCase.Category {
			problems = append(problems, fmt.Sprintf("%s: category %q, want %q", wantCase.Name, haveCase.Category, wantCase.Category))
		}
		if haveCase.Template != wantCase.Template {
			problems = append(problems, wantCase.Name+": template differs")
		}
		if !reflect.DeepEqual(haveCase.Data, wantCase.Data) {
			problems = append(problems, wantCase.Name+": data differs")
		}
		if !expectEqual(haveCase.Expect, wantCase.Expect) {
			problems = append(problems, fmt.Sprintf("%s: expect %s, want %s", wantCase.Name, showExpect(haveCase.Expect), showExpect(wantCase.Expect)))
		}
	}
	for name := range haveByName {
		problems = append(problems, name+": stale case in corpus")
	}
	if len(problems) == 0 {
		fmt.Printf("%s is up to date (%d cases)\n", corpusFile, len(want.Cases))
		return nil
	}
	sort.Strings(problems)
	for _, problem := range problems {
		fmt.Fprintln(os.Stderr, problem)
	}
	return fmt.Errorf("%s is stale; run go run . -write", corpusFile)
}

func expectEqual(a, b *expect) bool {
	if a == nil || b == nil {
		return a == b
	}
	if a.ErrorCode != b.ErrorCode {
		return false
	}
	if (a.Output == nil) != (b.Output == nil) {
		return false
	}
	return a.Output == nil || *a.Output == *b.Output
}

func showExpect(e *expect) string {
	if e == nil {
		return "<nil>"
	}
	if e.ErrorCode != "" {
		return e.ErrorCode
	}
	if e.Output == nil {
		return "<nil output>"
	}
	return fmt.Sprintf("output %q", *e.Output)
}
