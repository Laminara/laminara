package roles

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"strings"

	_ "github.com/go-sql-driver/mysql"
	_ "github.com/jackc/pgx/v5/stdlib"
	_ "modernc.org/sqlite"

	"github.com/laminara/laminara/server/internal/sqlschema"
)

func init() {
	RegisterSource("sql", newSQL)
}

type sqlConfig struct {
	Driver string `json:"driver"`
	DSN    string `json:"dsn"`
	Query  string `json:"query"`
}

type sqlSource struct {
	db    *sql.DB
	query string
}

func newSQL(raw json.RawMessage) (Source, error) {
	var cfg sqlConfig
	if err := json.Unmarshal(raw, &cfg); err != nil {
		return nil, errors.New("проверьте настройки SQL в roles.source.config")
	}
	driver, _, _, err := sqlschema.Dialect(cfg.Driver)
	if err != nil {
		return nil, errors.New("неизвестная СУБД для ролей. Доступны: " + strings.Join(sqlschema.Drivers(), ", "))
	}
	if strings.TrimSpace(cfg.DSN) == "" || strings.TrimSpace(cfg.Query) == "" {
		return nil, errors.New("для ролей укажите dsn и query в roles.source.config")
	}
	db, err := sql.Open(driver, cfg.DSN)
	if err != nil {
		return nil, errors.New("не удалось открыть базу ролей, проверьте roles.source.config.dsn")
	}
	return &sqlSource{db: db, query: cfg.Query}, nil
}

func (s *sqlSource) Role(ctx context.Context, player Player, build string) (Role, error) {
	var name, color sql.NullString
	err := s.db.QueryRowContext(ctx, s.query, player.UUID, player.Username, build).Scan(&name, &color)
	if errors.Is(err, sql.ErrNoRows) {
		return Role{}, nil
	}
	if err != nil {
		return Role{}, err
	}
	if name.String == "" {
		return Role{}, nil
	}
	return Role{Name: name.String, Color: color.String}, nil
}
