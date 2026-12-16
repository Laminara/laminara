package roles

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"maps"
	"slices"
	"strings"
	"sync"
	"time"
	"unicode/utf8"
)

type Role struct {
	Name, Color string
}

type Player struct {
	UUID, Username string
}

type Source interface {
	Role(ctx context.Context, player Player, build string) (Role, error)
}

type SourceFactory func(json.RawMessage) (Source, error)

var sourceFactories = map[string]SourceFactory{}

func RegisterSource(name string, factory SourceFactory) {
	sourceFactories[name] = factory
}

func SourceNames() []string {
	return slices.Sorted(maps.Keys(sourceFactories))
}

type SourceConfig struct {
	Type   string          `json:"type"`
	Config json.RawMessage `json:"config"`
}

type Config struct {
	Source SourceConfig `json:"source"`
}

const cacheTTL = time.Minute

type cacheKey struct {
	uuid, build string
}

type cachedRole struct {
	once    sync.Once
	role    Role
	expires time.Time
}

type Service struct {
	source    Source
	mu        sync.Mutex
	cache     map[cacheKey]*cachedRole
	nextSweep time.Time
}

func New(cfg *Config) (*Service, error) {
	if cfg == nil || cfg.Source.Type == "" {
		return nil, nil
	}
	factory, ok := sourceFactories[cfg.Source.Type]
	if !ok {
		return nil, fmt.Errorf("неизвестный источник ролей «%s». Доступные источники: %s", cfg.Source.Type, strings.Join(SourceNames(), ", "))
	}
	source, err := factory(cfg.Source.Config)
	if err != nil {
		return nil, err
	}
	return newService(source), nil
}

func newService(source Source) *Service {
	return &Service{source: source, cache: make(map[cacheKey]*cachedRole)}
}

func (s *Service) entry(key cacheKey) *cachedRole {
	s.mu.Lock()
	defer s.mu.Unlock()
	now := time.Now()
	if !now.Before(s.nextSweep) {
		maps.DeleteFunc(s.cache, func(_ cacheKey, entry *cachedRole) bool {
			return !now.Before(entry.expires)
		})
		s.nextSweep = now.Add(cacheTTL)
	}
	entry := s.cache[key]
	if entry == nil || !now.Before(entry.expires) {
		entry = &cachedRole{expires: now.Add(cacheTTL)}
		s.cache[key] = entry
	}
	return entry
}

func (s *Service) Role(ctx context.Context, player Player, build string) Role {
	if s == nil {
		return Role{}
	}
	entry := s.entry(cacheKey{uuid: player.UUID, build: build})
	entry.once.Do(func() {
		role, err := s.source.Role(ctx, player, build)
		if err == nil && (!utf8.ValidString(role.Name) || !utf8.ValidString(role.Color)) {
			err = fmt.Errorf("название или цвет роли содержит недопустимые байты UTF-8")
		}
		if err != nil {
			slog.Warn("не удалось получить роль игрока", "source", "roles", "uuid", player.UUID, "сборка", build, "ошибка", err)
			return
		}
		entry.role = role
	})
	return entry.role
}
