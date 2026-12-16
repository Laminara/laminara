package roles

import (
	"context"
	"fmt"
	"io"
	"time"

	"github.com/google/uuid"

	"github.com/laminara/laminara/server/internal/diag"
)

func (cfg *Config) Check(ctx context.Context, probe *diag.Probe) {
	service, err := New(cfg)
	if err != nil {
		probe.Fail("роли", err.Error(), diag.Remedy{Hint: "проверьте настройки источника в roles.source"})
		return
	}
	if service == nil {
		probe.Skip("роли", "роли не настроены")
		return
	}
	if closer, ok := service.source.(io.Closer); ok {
		defer closer.Close()
	}
	checker, ok := service.source.(diag.Checker)
	if !ok {
		probe.Skip("роли", "источник %s не умеет проверять себя", cfg.Source.Type)
		return
	}
	checker.Check(ctx, probe)
}

func (s *sqlSource) Close() error {
	return s.db.Close()
}

func (s *sqlSource) Check(ctx context.Context, probe *diag.Probe) {
	pingCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	if err := s.db.PingContext(pingCtx); err != nil {
		probe.Fail("роли", fmt.Sprintf("база ролей не отвечает: %v", err), diag.Remedy{
			Hint: "проверьте roles.source.config.dsn и доступность базы",
		})
		return
	}
	if _, err := s.Role(ctx, Player{UUID: uuid.Nil.String()}, ""); err != nil {
		probe.Fail("роли", fmt.Sprintf("запрос роли не выполняется: %v", err), diag.Remedy{
			Hint: "проверьте roles.source.config.query и убедитесь, что пользователь базы может читать таблицы",
		})
		return
	}
	probe.OK("роли", "база отвечает, запрос выполняется")
}
