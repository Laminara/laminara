package pathpolicy

import (
	"fmt"
	"strings"
	"unicode"

	corev1 "github.com/laminara/laminara/gen/go/laminara/core/v1"
)

func Match(pattern, path string) bool {
	pattern = strings.TrimSpace(pattern)
	if pattern == "" {
		return false
	}
	if strings.HasSuffix(pattern, "/") {
		pattern += "**"
	}
	return matchSegments(strings.Split(pattern, "/"), strings.Split(path, "/"))
}

func matchSegments(pat, name []string) bool {
	if len(pat) == 0 {
		return len(name) == 0
	}
	if pat[0] == "**" {
		for i := 0; i <= len(name); i++ {
			if matchSegments(pat[1:], name[i:]) {
				return true
			}
		}
		return false
	}
	if len(name) == 0 {
		return false
	}
	if !matchSegment(pat[0], name[0]) {
		return false
	}
	return matchSegments(pat[1:], name[1:])
}

func matchSegment(pattern, s string) bool {
	star, mark, p, i := -1, 0, 0, 0
	for i < len(s) {
		if p < len(pattern) && pattern[p] == s[i] {
			p++
			i++
		} else if p < len(pattern) && pattern[p] == '*' {
			star, mark = p, i
			p++
		} else if star != -1 {
			p = star + 1
			mark++
			i = mark
		} else {
			return false
		}
	}
	for p < len(pattern) && pattern[p] == '*' {
		p++
	}
	return p == len(pattern)
}

func Resolve(path string, userWritable, enforced []string) corev1.FilePolicy {
	policy, _, _ := ResolveGroups(path, nil, nil, enforced, userWritable)
	return policy
}

// ResolveGroups раскладывает путь по группам синхронизации.
// Приоритет: verifyExclusion > liveVerify > enforced > userWritable > обычный.
// excluded означает «путь не учитывается ни в каких проверках»,
// verified — «путь дополнительно проверяется вживую во время игры».
func ResolveGroups(path string, exclusion, verify, enforced, userWritable []string) (policy corev1.FilePolicy, excluded bool, verified bool) {
	for _, pattern := range exclusion {
		if Match(pattern, path) {
			return corev1.FilePolicy_FILE_POLICY_UNSPECIFIED, true, false
		}
	}
	for _, pattern := range verify {
		if Match(pattern, path) {
			return corev1.FilePolicy_FILE_POLICY_ENFORCED, false, true
		}
	}
	for _, pattern := range enforced {
		if Match(pattern, path) {
			return corev1.FilePolicy_FILE_POLICY_ENFORCED, false, false
		}
	}
	for _, pattern := range userWritable {
		if Match(pattern, path) {
			return corev1.FilePolicy_FILE_POLICY_USER_WRITABLE, false, false
		}
	}
	return corev1.FilePolicy_FILE_POLICY_UNSPECIFIED, false, false
}

// MatchAny сообщает, совпадает ли путь хотя бы с одним шаблоном.
func MatchAny(path string, patterns []string) bool {
	for _, pattern := range patterns {
		if Match(pattern, path) {
			return true
		}
	}
	return false
}

// ValidatePatterns проверяет синтаксис шаблонов пути.
func ValidatePatterns(kind string, patterns []string) error {
	seen := map[string]bool{}
	for _, pattern := range patterns {
		trimmed := strings.TrimSpace(pattern)
		if trimmed == "" {
			return fmt.Errorf("%s: пустой шаблон", kind)
		}
		if trimmed != pattern {
			return fmt.Errorf("%s: шаблон %q содержит пробелы по краям", kind, pattern)
		}
		if strings.ContainsAny(trimmed, "\\\x00:") || strings.ContainsFunc(trimmed, unicode.IsControl) {
			return fmt.Errorf("%s: недопустимые символы в шаблоне %q", kind, pattern)
		}
		if strings.HasPrefix(trimmed, "/") {
			return fmt.Errorf("%s: шаблон %q должен быть относительным", kind, pattern)
		}
		for _, part := range strings.Split(strings.TrimSuffix(trimmed, "/"), "/") {
			if part == "" || part == "." || part == ".." {
				return fmt.Errorf("%s: недопустимый сегмент в шаблоне %q", kind, pattern)
			}
		}
		lower := strings.ToLower(trimmed)
		if lower == ".laminara" || strings.HasPrefix(lower, ".laminara/") || strings.HasPrefix(lower, ".laminara") || strings.HasPrefix(strings.Split(lower, "/")[0], "laminara.") {
			return fmt.Errorf("%s: шаблон %q задаёт клиентское состояние лаунчера", kind, pattern)
		}
		if seen[trimmed] {
			return fmt.Errorf("%s: шаблон %q повторяется", kind, pattern)
		}
		seen[trimmed] = true
	}
	return nil
}
