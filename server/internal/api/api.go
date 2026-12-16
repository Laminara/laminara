package api

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"strconv"
	"strings"
	"time"

	"connectrpc.com/connect"

	apiv1 "github.com/laminara/laminara/gen/go/laminara/api/v1"
	"github.com/laminara/laminara/gen/go/laminara/api/v1/apiv1connect"
	"github.com/laminara/laminara/server/internal/access"
	"github.com/laminara/laminara/server/internal/auth"
	"github.com/laminara/laminara/server/internal/catalog"
	"github.com/laminara/laminara/server/internal/clientaddr"
	"github.com/laminara/laminara/server/internal/crash"
	"github.com/laminara/laminara/server/internal/hwid"
	"github.com/laminara/laminara/server/internal/launchersvc"
	"github.com/laminara/laminara/server/internal/news"
	"github.com/laminara/laminara/server/internal/ratelimit"
	"github.com/laminara/laminara/server/internal/roles"
	"github.com/laminara/laminara/server/internal/storage"
)

type Service struct {
	accountPolicy *apiv1.AccountPolicy
	auth          *auth.Service
	catalog       *catalog.Catalog
	releases      *launchersvc.Releases
	access        *access.Controller
	machines      *hwid.Gate
	limits        *ratelimit.Guard
	proxies       *clientaddr.Trust
	news          *news.Service
	roles         *roles.Service
	crashes       *crash.Service
	log           *slog.Logger
	tokens        *tokenCache
}

type Options struct {
	AccountPolicy *apiv1.AccountPolicy
	Auth          *auth.Service
	Catalog       *catalog.Catalog
	Releases      *launchersvc.Releases
	Access        *access.Controller
	Machines      *hwid.Gate
	Limits        *ratelimit.Guard
	Proxies       *clientaddr.Trust
	News          *news.Service
	Roles         *roles.Service
	Crashes       *crash.Service
	Log           *slog.Logger
}

func NewService(opts Options) *Service {
	return &Service{
		accountPolicy: opts.AccountPolicy,
		auth:          opts.Auth,
		catalog:       opts.Catalog,
		releases:      opts.Releases,
		access:        opts.Access,
		machines:      opts.Machines,
		limits:        opts.Limits,
		proxies:       opts.Proxies,
		news:          opts.News,
		roles:         opts.Roles,
		crashes:       opts.Crashes,
		log:           opts.Log,
		tokens:        newTokenCache(),
	}
}

func (s *Service) GetAccountPolicy(_ context.Context, _ *connect.Request[apiv1.GetAccountPolicyRequest]) (*connect.Response[apiv1.GetAccountPolicyResponse], error) {
	policy := s.accountPolicy
	if policy == nil {
		policy = &apiv1.AccountPolicy{MaxAccounts: 1}
	}
	return connect.NewResponse(&apiv1.GetAccountPolicyResponse{Policy: policy}), nil
}

func (s *Service) GetNews(ctx context.Context, _ *connect.Request[apiv1.GetNewsRequest]) (*connect.Response[apiv1.GetNewsResponse], error) {
	return connect.NewResponse(&apiv1.GetNewsResponse{Items: s.news.Latest(ctx)}), nil
}

func (s *Service) CheckUpdate(_ context.Context, _ *connect.Request[apiv1.CheckUpdateRequest]) (*connect.Response[apiv1.CheckUpdateResponse], error) {
	canonical, signature, err := s.releases.Current()
	if err != nil {
		return nil, err
	}
	return connect.NewResponse(&apiv1.CheckUpdateResponse{Release: canonical, Signature: signature}), nil
}

const maxRequestBytes = 1 << 20

func Handler(service *Service, backend storage.Backend, xAccel bool) http.Handler {
	mux := http.NewServeMux()
	mux.Handle(apiv1connect.NewLauncherServiceHandler(service, connect.WithReadMaxBytes(maxRequestBytes)))
	mux.Handle("/objects/", service.ObjectHandler(backend, xAccel))
	mux.Handle(downloadPrefix, service.DownloadHandler())
	mux.Handle(downloadPrefix+"/", service.DownloadHandler())
	return mux
}

var errSignInUnavailable = errors.New("сервер входа сейчас недоступен, попробуйте позже")

func brokenPart(err error) string {
	switch {
	case errors.Is(err, auth.ErrSourceUnavailable):
		return "источник аккаунтов"
	case errors.Is(err, auth.ErrSessionsUnavailable):
		return "хранилище сессий"
	default:
		return ""
	}
}

func (s *Service) Login(ctx context.Context, req *connect.Request[apiv1.LoginRequest]) (*connect.Response[apiv1.LoginResponse], error) {
	if s.auth == nil {
		return nil, connect.NewError(connect.CodeUnimplemented, errors.New("вход не настроен на сервере"))
	}
	address := s.proxies.Of(req.Header(), req.Peer().Addr)
	if !s.limits.SignInAllowed(ctx, address, req.Msg.Username) {
		return nil, connect.NewError(connect.CodeResourceExhausted, errTooManyAttempts)
	}
	tokens, err := s.auth.Login(ctx, req.Msg.Username, req.Msg.Password, req.Msg.TwoFactorCode)
	if err != nil {
		if errors.Is(err, auth.ErrTwoFactorRequired) {
			return nil, twoFactorError()
		}
		if broken := brokenPart(err); broken != "" {
			s.log.Error("вход не дошёл до проверки пароля",
				"source", "api",
				"кто", req.Msg.Username,
				"что не отвечает", broken,
				"ошибка", err,
			)
			return nil, connect.NewError(connect.CodeUnavailable, errSignInUnavailable)
		}
		s.limits.SignInFailed(ctx, address, req.Msg.Username)
		return nil, connect.NewError(connect.CodeUnauthenticated, err)
	}
	if !s.machines.Enabled() {
		return connect.NewResponse(&apiv1.LoginResponse{Tokens: toTokens(tokens)}), nil
	}
	identity, err := s.auth.ValidateAccess(ctx, tokens.Access)
	if err != nil {
		return nil, err
	}
	verdict, err := s.machines.Check(ctx, hwid.IdentityOf(identity), req.Msg.Machine, s.proxies.Of(req.Header(), req.Peer().Addr))
	if err != nil {
		_ = s.auth.Logout(ctx, tokens.Access)
		return nil, machineError(err)
	}
	return connect.NewResponse(&apiv1.LoginResponse{Tokens: toTokens(tokens), Machine: verdict}), nil
}

func (s *Service) Refresh(ctx context.Context, req *connect.Request[apiv1.RefreshRequest]) (*connect.Response[apiv1.RefreshResponse], error) {
	if s.auth == nil {
		return nil, connect.NewError(connect.CodeUnimplemented, errors.New("вход не настроен на сервере"))
	}
	tokens, err := s.auth.Refresh(ctx, req.Msg.Refresh)
	if err != nil {
		return nil, connect.NewError(connect.CodeUnauthenticated, err)
	}
	return connect.NewResponse(&apiv1.RefreshResponse{Tokens: toTokens(tokens)}), nil
}

func (s *Service) ListProfiles(ctx context.Context, req *connect.Request[apiv1.ListProfilesRequest]) (*connect.Response[apiv1.ListProfilesResponse], error) {
	summaries, err := s.catalog.Summaries(req.Msg.Platform)
	if err != nil {
		return nil, err
	}
	subject, state := s.subjectOf(ctx, req.Header())
	memo := s.access.Memo(subject)
	player := roles.Player{UUID: subject.UUID, Username: subject.Username}
	withRoles := state == tokenValid && s.roles != nil
	roleCtx := ctx
	if withRoles {
		var cancel context.CancelFunc
		roleCtx, cancel = context.WithTimeout(ctx, 2*time.Second)
		defer cancel()
	}
	resp := &apiv1.ListProfilesResponse{}
	for _, summary := range summaries {
		decision := memo.Decide(ctx, summary.Name)
		if !decision.Allowed && decision.Hidden {
			continue
		}
		var role roles.Role
		if withRoles && roleCtx.Err() == nil {
			role = s.roles.Role(roleCtx, player, summary.Name)
		}
		resp.Profiles = append(resp.Profiles, &apiv1.ProfileSummary{
			Name:             summary.Name,
			Version:          summary.Version,
			MinecraftVersion: summary.Minecraft,
			TotalSize:        summary.TotalSize,
			ServerAddress:    summary.ServerAddress,
			Tagline:          summary.Tagline,
			Description:      summary.Description,
			Banner:           summary.Banner,
			Cover:            summary.Cover,
			Role:             role.Name,
			RoleColor:        role.Color,
			Loader:           summary.Loader,
			HasFeatures:      summary.HasFeatures,
			Platforms:        summary.Platforms,
			Locked:           !decision.Allowed,
			LockReason:       decision.Reason,
		})
	}
	return connect.NewResponse(resp), nil
}

func (s *Service) GetManifest(ctx context.Context, req *connect.Request[apiv1.GetManifestRequest]) (*connect.Response[apiv1.GetManifestResponse], error) {
	subject, state := s.subjectOf(ctx, req.Header())
	if state == tokenUnknown {
		return nil, connect.NewError(connect.CodeUnavailable, errSignInUnavailable)
	}
	if state == tokenStale {
		return nil, connect.NewError(connect.CodeUnauthenticated, errStaleSession)
	}
	decision := s.access.Decide(ctx, req.Msg.Profile, subject)
	if !decision.Allowed {
		if decision.Hidden {
			return nil, connect.NewError(connect.CodeNotFound, catalog.ErrNotFound)
		}
		return nil, connect.NewError(connect.CodePermissionDenied, errors.New(decision.Reason))
	}
	canonical, signature, err := s.catalog.Get(req.Msg.Profile, req.Msg.Platform)
	if errors.Is(err, catalog.ErrNotFound) {
		return nil, connect.NewError(connect.CodeNotFound, err)
	}
	if errors.Is(err, catalog.ErrPlatformUnavailable) {
		return nil, connect.NewError(connect.CodeFailedPrecondition, err)
	}
	if err != nil {
		return nil, err
	}
	return connect.NewResponse(&apiv1.GetManifestResponse{Manifest: canonical, Signature: signature}), nil
}

func (s *Service) allowedObject(r *http.Request, key string) (allowed bool, stale bool) {
	if !s.access.Guarded() {
		return true, false
	}
	subject, state := s.subjectOf(r.Context(), r.Header)
	if state == tokenStale || state == tokenUnknown {
		return false, true
	}
	owners, err := s.catalog.Owners(key)
	if err != nil {
		return false, false
	}
	memo := s.access.Memo(subject)
	for _, owner := range owners {
		if memo.Decide(r.Context(), owner).Allowed {
			return true, false
		}
	}
	return len(owners) == 0 && s.isLauncherArtifact(key), false
}

func (s *Service) isLauncherArtifact(key string) bool {
	releases, err := s.releases.All()
	if err != nil {
		return false
	}
	for _, release := range releases {
		for _, artifact := range release.Artifacts {
			if artifact.Object == nil || artifact.Object.Hash == nil {
				continue
			}
			if storage.ObjectKey(artifact.Object.Hash.Algo, artifact.Object.Hash.Value) == key {
				return true
			}
		}
	}
	return false
}

func (s *Service) cachePolicy() string {
	if s.access.Guarded() {
		return "private, immutable, max-age=31536000"
	}
	return "public, immutable, max-age=31536000"
}

func (s *Service) ObjectHandler(backend storage.Backend, xAccel bool) http.Handler {
	serve := ObjectHandler(backend, xAccel, s.cachePolicy())
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		allowed, stale := s.allowedObject(r, strings.TrimPrefix(r.URL.Path, "/objects/"))
		if stale {
			w.Header().Set("WWW-Authenticate", "Bearer")
			http.Error(w, errStaleSession.Error(), http.StatusUnauthorized)
			return
		}
		if !allowed {
			http.Error(w, "object not found", http.StatusNotFound)
			return
		}
		serve.ServeHTTP(w, r)
	})
}

func ObjectHandler(backend storage.Backend, xAccel bool, cachePolicy string) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		key := strings.TrimPrefix(r.URL.Path, "/objects/")
		if key == "" || strings.Contains(key, "..") {
			http.Error(w, "bad object key", http.StatusBadRequest)
			return
		}
		filename := sanitiseName(r.URL.Query().Get("filename"))
		if r.URL.Query().Get("filename") == "" {
			filename = ""
		}
		location, err := storage.LocateNamed(r.Context(), backend, key, time.Hour, filename)
		if err == nil && location.Kind == storage.LocationURL {
			http.Redirect(w, r, location.URL, http.StatusFound)
			return
		}
		if filename != "" {
			w.Header().Set("Content-Disposition", "attachment; filename="+strconv.Quote(filename))
		}
		if xAccel && err == nil && location.Kind == storage.LocationInternal && location.InternalPath != "" {
			w.Header().Set("Cache-Control", cachePolicy)
			w.Header().Set("X-Accel-Redirect", location.InternalPath)
			return
		}
		reader, err := backend.Get(r.Context(), key)
		if err != nil {
			http.Error(w, "object not found", http.StatusNotFound)
			return
		}
		defer reader.Close()
		w.Header().Set("Cache-Control", cachePolicy)
		if seekable, ok := reader.(io.ReadSeeker); ok {
			w.Header().Set("ETag", strconv.Quote(key))
			w.Header().Set("Content-Type", "application/octet-stream")
			http.ServeContent(w, r, "", time.Time{}, seekable)
			return
		}
		_, _ = io.Copy(w, reader)
	})
}

func toTokens(tokens *auth.Tokens) *apiv1.Tokens {
	return &apiv1.Tokens{
		Access:                  tokens.Access,
		AccessExpiresUnixNanos:  tokens.AccessExpires.UnixNano(),
		Refresh:                 tokens.Refresh,
		RefreshExpiresUnixNanos: tokens.RefreshExpires.UnixNano(),
	}
}

func sanitiseName(name string) string {
	cleaned := strings.Map(func(r rune) rune {
		if r < 0x20 || strings.ContainsRune(`/\"`, r) {
			return -1
		}
		return r
	}, name)
	if cleaned == "" {
		return "laminara"
	}
	return cleaned
}
