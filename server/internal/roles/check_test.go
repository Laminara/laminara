package roles

import (
	"encoding/json"
	"strings"
	"testing"

	"github.com/laminara/laminara/server/internal/diag"
)

func TestCheckRoles(t *testing.T) {
	for _, test := range []struct {
		name    string
		cfg     *Config
		verdict diag.Verdict
		detail  string
	}{
		{"нет блока", nil, diag.Skipped, "роли не настроены"},
		{"нет источника", &Config{}, diag.Skipped, "роли не настроены"},
		{"неизвестный источник", &Config{Source: SourceConfig{Type: "missing"}}, diag.Fail, "missing"},
	} {
		t.Run(test.name, func(t *testing.T) {
			probe := diag.New("roles")
			test.cfg.Check(t.Context(), probe)
			results := probe.Results()
			if len(results) != 1 || results[0].Verdict != test.verdict || !strings.Contains(results[0].Detail, test.detail) {
				t.Fatalf("результаты проверки: %+v", results)
			}
		})
	}
}

func TestCheckSQLRoles(t *testing.T) {
	for _, test := range []struct {
		name    string
		query   string
		verdict diag.Verdict
	}{
		{"есть строка", `SELECT 'Игрок', NULL LIMIT CASE WHEN ? = '00000000-0000-0000-0000-000000000000' AND ? = '' AND ? = '' THEN 1 END`, diag.OK},
		{"нет строк", "SELECT ?, ? WHERE ? <> ''", diag.OK},
		{"ошибка запроса", "SELECT ?, ? FROM missing_roles WHERE build = ?", diag.Fail},
	} {
		t.Run(test.name, func(t *testing.T) {
			raw, err := json.Marshal(sqlConfig{Driver: "sqlite", DSN: ":memory:", Query: test.query})
			if err != nil {
				t.Fatal(err)
			}
			cfg := Config{Source: SourceConfig{Type: "sql", Config: raw}}
			probe := diag.New("roles")
			cfg.Check(t.Context(), probe)
			results := probe.Results()
			if len(results) != 1 || results[0].Verdict != test.verdict {
				t.Fatalf("результаты проверки: %+v", results)
			}
			if test.verdict == diag.Fail {
				result := results[0]
				if !strings.Contains(result.Detail, "missing_roles") || !strings.Contains(result.Remedy.Hint, "roles.source.config.query") ||
					!strings.Contains(result.Remedy.Hint, "читать таблицы") {
					t.Fatalf("нет причины ошибки или подсказки: %+v", result)
				}
			}
		})
	}
}
