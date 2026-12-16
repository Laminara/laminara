package roles

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"
	"testing/synctest"
	"time"
)

type fakeSource struct {
	calls int
	err   error
}

func (s *fakeSource) Role(_ context.Context, player Player, build string) (Role, error) {
	s.calls++
	return Role{Name: player.Username + " " + build, Color: "#f50000"}, s.err
}

func TestCacheByPlayerAndBuild(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		source := &fakeSource{}
		service := newService(source)
		player := Player{UUID: "1", Username: "Иван"}
		want := Role{Name: "Иван Мир", Color: "#f50000"}
		for range 3 {
			if got := service.Role(t.Context(), player, "Мир"); got != want || source.calls != 1 {
				t.Fatalf("роль %v, вызовов %d", got, source.calls)
			}
			time.Sleep(20 * time.Second)
		}
		service.Role(t.Context(), player, "Мир")
		service.Role(t.Context(), player, "Остров")
		service.Role(t.Context(), Player{UUID: "2", Username: player.Username}, "Мир")
		if source.calls != 4 {
			t.Fatalf("после истечения срока и смены ключа ожидалось 4 вызова, получено %d", source.calls)
		}
	})
}

func TestSourceErrorCachesEmptyRole(t *testing.T) {
	source := &fakeSource{err: errors.New("база недоступна")}
	service := newService(source)
	for range 2 {
		if got := service.Role(t.Context(), Player{UUID: "1"}, "Мир"); got != (Role{}) || source.calls != 1 {
			t.Fatalf("роль %v, вызовов %d", got, source.calls)
		}
	}
}

func TestUnknownSource(t *testing.T) {
	_, err := New(&Config{Source: SourceConfig{Type: "missing"}})
	if err == nil || !strings.Contains(err.Error(), "неизвестный источник ролей") ||
		!strings.Contains(err.Error(), "missing") || !strings.Contains(err.Error(), "sql") {
		t.Fatalf("ошибка для неизвестного источника: %v", err)
	}
}

func TestSQLRole(t *testing.T) {
	config, err := json.Marshal(sqlConfig{
		Driver: "sqlite",
		DSN:    ":memory:",
		Query: `WITH roles(build, name, color) AS (VALUES
			('Мир', 'Модератор', '#f50000'),
			('Без цвета', 'Модератор', NULL),
			('Без названия', NULL, '#f50000'),
			('Пустое название', '', '#f50000')
		) SELECT name, color FROM roles WHERE ? = '1' AND ? = 'Иван' AND build = ?`,
	})
	if err != nil {
		t.Fatal(err)
	}
	service, err := New(&Config{Source: SourceConfig{Type: "sql", Config: config}})
	if err != nil {
		t.Fatal(err)
	}
	defer service.source.(*sqlSource).db.Close()
	player := Player{UUID: "1", Username: "Иван"}
	for _, test := range []struct {
		build string
		want  Role
	}{
		{"Мир", Role{Name: "Модератор", Color: "#f50000"}},
		{"Остров", Role{}},
		{"Без цвета", Role{Name: "Модератор"}},
		{"Без названия", Role{}},
		{"Пустое название", Role{}},
	} {
		t.Run(test.build, func(t *testing.T) {
			got, err := service.source.Role(t.Context(), player, test.build)
			if err != nil || got != test.want {
				t.Fatalf("роль %v, ожидалась %v, ошибка %v", got, test.want, err)
			}
		})
	}
}
