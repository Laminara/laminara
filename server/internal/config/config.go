package config

import (
	"encoding/json"
	"os"
	"strings"
	"time"

	"github.com/laminara/laminara/server/internal/access"
	"github.com/laminara/laminara/server/internal/crash"
	"github.com/laminara/laminara/server/internal/duration"
	"github.com/laminara/laminara/server/internal/hwid"
	"github.com/laminara/laminara/server/internal/news"
	"github.com/laminara/laminara/server/internal/ratelimit"
	"github.com/laminara/laminara/server/internal/redisconf"
	"github.com/laminara/laminara/server/internal/roles"
	"github.com/laminara/laminara/server/internal/webconsole"
)

type Config struct {
	Admin     *AdminConfig       `json:"admin"`
	Auth      *AuthConfig        `json:"auth"`
	Storage   *StorageConfig     `json:"storage"`
	Build     *BuildConfig       `json:"build"`
	API       *APIConfig         `json:"api"`
	Yggdrasil *YggdrasilConfig   `json:"yggdrasil"`
	Modules   *ModulesConfig     `json:"modules"`
	Launcher  *LauncherConfig    `json:"launcher"`
	Branding  *BrandingConfig    `json:"branding"`
	Access    *access.Config     `json:"access"`
	HWID      *hwid.Config       `json:"hwid"`
	RateLimit *ratelimit.Config  `json:"rateLimit"`
	News      *news.Config       `json:"news"`
	Roles     *roles.Config      `json:"roles,omitempty"`
	Console   *webconsole.Config `json:"console"`
	Update    *UpdateConfig      `json:"update"`
	Log       *LogConfig         `json:"log"`
	Crashes   *crash.Config      `json:"crashReports"`
}

type AdminConfig struct {
	Addr                  string `json:"addr"`
	TLSCert               string `json:"tlsCert"`
	TLSKey                string `json:"tlsKey"`
	AllowInsecureLoopback bool   `json:"allowInsecureLoopback"`
	TokensPath            string `json:"tokensPath"`
	JobsDir               string `json:"jobsDir"`
}

type BrandingConfig struct {
	Name            string `json:"name"`
	WindowTitle     string `json:"windowTitle"`
	Tagline         string `json:"tagline"`
	PrimaryColor    string `json:"primaryColor"`
	PrimaryInk      string `json:"primaryInk"`
	BackgroundColor string `json:"backgroundColor"`
	LogoPath        string `json:"logoPath"`
	HeroMediaPath   string `json:"heroMediaPath"`
	SiteURL         string `json:"siteUrl"`
	FolderName      string `json:"folderName"`
}

type LogConfig struct {
	Level     string   `json:"level"`
	Format    string   `json:"format"`
	File      string   `json:"file"`
	MaxSizeMB int      `json:"maxSizeMB"`
	Keep      int      `json:"keep"`
	MaxAge    Duration `json:"maxAge"`
}

type UpdateConfig struct {
	Check    *bool    `json:"check"`
	Install  bool     `json:"install"`
	Repo     string   `json:"repo"`
	Interval Duration `json:"interval"`
}

func (u *UpdateConfig) Checks() bool {
	if u == nil || u.Check == nil {
		return true
	}
	return *u.Check
}

func (u *UpdateConfig) Installs() bool {
	return u != nil && u.Install
}

func (u *UpdateConfig) RepoOr(fallback string) string {
	if u == nil || u.Repo == "" {
		return fallback
	}
	return u.Repo
}

func (u *UpdateConfig) IntervalOr(fallback time.Duration) time.Duration {
	if u == nil || u.Interval.Duration() <= 0 {
		return fallback
	}
	return u.Interval.Duration()
}

type LauncherConfig struct {
	MultiAccount bool                    `json:"multiAccount"`
	MaxAccounts  int                     `json:"maxAccounts"`
	Dir          string                  `json:"dir"`
	Endpoints    []string                `json:"endpoints"`
	AutoBake     *bool                   `json:"autoBake"`
	Templates    *LauncherTemplateSource `json:"templates"`
}

type LauncherTemplateSource struct {
	Repo  string `json:"repo"`
	Token string `json:"token"`
}

func (l *LauncherConfig) TemplateRepoOr(fallback string) string {
	if l == nil || l.Templates == nil || strings.TrimSpace(l.Templates.Repo) == "" {
		return fallback
	}
	return strings.TrimSpace(l.Templates.Repo)
}

func (l *LauncherConfig) TemplateToken() string {
	if l == nil || l.Templates == nil {
		return ""
	}
	return strings.TrimSpace(l.Templates.Token)
}

func (l *LauncherConfig) AccountLimit() int {
	if l == nil || !l.MultiAccount {
		return 1
	}
	if l.MaxAccounts == 0 {
		return 5
	}
	return l.MaxAccounts
}

func (l *LauncherConfig) Bakes() bool {
	return l != nil && (l.AutoBake == nil || *l.AutoBake)
}

type ModulesConfig struct {
	Dir    string                     `json:"dir"`
	Config map[string]json.RawMessage `json:"config"`
}

type StorageConfig struct {
	Backend string          `json:"backend"`
	Config  json.RawMessage `json:"config"`
}

type BuildConfig struct {
	ProfilesDir        string   `json:"profilesDir"`
	SigningKeyPath     string   `json:"signingKeyPath"`
	TrustedSigningKeys []string `json:"trustedSigningKeys"`
}

type APIConfig struct {
	Metrics        bool     `json:"metrics"`
	Addr           string   `json:"addr"`
	XAccel         bool     `json:"xAccel"`
	TrustedProxies []string `json:"trustedProxies"`
}

type YggdrasilConfig struct {
	Enabled        bool            `json:"enabled"`
	ServerName     string          `json:"serverName"`
	RSAKeyPath     string          `json:"rsaKeyPath"`
	SkinProvider   string          `json:"skinProvider"`
	SkinConfig     json.RawMessage `json:"skinConfig"`
	SkinDomains    []string        `json:"skinDomains"`
	MirrorTextures *bool           `json:"mirrorTextures"`
}

func (y *YggdrasilConfig) Mirrors() bool {
	return y != nil && (y.MirrorTextures == nil || *y.MirrorTextures)
}

type AuthConfig struct {
	Provider   string          `json:"provider"`
	Config     json.RawMessage `json:"config"`
	AccessTTL  Duration        `json:"accessTTL"`
	RefreshTTL Duration        `json:"refreshTTL"`
	Sessions   SessionConfig   `json:"sessions"`
}

type SessionConfig struct {
	Backend string           `json:"backend"`
	Redis   redisconf.Config `json:"redis"`
}

func (s *SessionConfig) UnmarshalJSON(data []byte) error {
	type plain SessionConfig
	var raw struct {
		plain
		RedisAddr string `json:"redisAddr"`
	}
	if err := json.Unmarshal(data, &raw); err != nil {
		return err
	}
	*s = SessionConfig(raw.plain)
	s.Redis = s.Redis.WithFallbackAddr(raw.RedisAddr)
	return nil
}

type Duration = duration.Duration

func LoadChecked(path string) (*Config, error) {
	cfg, err := Load(path)
	if err != nil {
		return nil, err
	}
	if err := Validate(cfg); err != nil {
		return nil, err
	}
	return cfg, nil
}

func Load(path string) (*Config, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	return Parse(data, path)
}

func Parse(data []byte, path string) (*Config, error) {
	var err error
	data, err = Resolve(data, path)
	if err != nil {
		return nil, err
	}
	var cfg Config
	if err := json.Unmarshal(data, &cfg); err != nil {
		return nil, err
	}
	withDefaults(&cfg, path)
	return &cfg, nil
}
