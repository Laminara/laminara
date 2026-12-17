package pathpolicy

import (
	"strings"
	"testing"

	corev1 "github.com/laminara/laminara/gen/go/laminara/core/v1"
)

func TestMatch(t *testing.T) {
	cases := []struct {
		pattern, path string
		want          bool
	}{
		{"options.txt", "options.txt", true},
		{"options.txt", "config/options.txt", false},
		{"config/", "config/foo.json", true},
		{"config/", "config", true},
		{"config/", "configs/foo", false},
		{"config/**", "config/a/b/c.json", true},
		{"saves/**", "saves", true},
		{"screenshots/*.png", "screenshots/a.png", true},
		{"screenshots/*.png", "screenshots/sub/a.png", false},
		{"**/*.log", "logs/latest.log", true},
		{"**/*.log", "a/b/c.log", true},
		{"**/mymods/**", "x/mymods/y.jar", true},
		{"config/anticheat/**", "config/anticheat/rules.toml", true},
		{"config/anticheat/**", "config/other.toml", false},
	}
	for _, c := range cases {
		if got := Match(c.pattern, c.path); got != c.want {
			t.Errorf("Match(%q, %q) = %v, want %v", c.pattern, c.path, got, c.want)
		}
	}
}

func TestResolvePrecedence(t *testing.T) {
	uw := []string{"config/"}
	enf := []string{"config/anticheat/**"}
	if got := Resolve("config/anticheat/rules.toml", uw, enf); got != corev1.FilePolicy_FILE_POLICY_ENFORCED {
		t.Errorf("enforced must win inside a user_writable dir, got %v", got)
	}
	if got := Resolve("config/options.json", uw, enf); got != corev1.FilePolicy_FILE_POLICY_USER_WRITABLE {
		t.Errorf("expected user_writable, got %v", got)
	}
	if got := Resolve("mods/foo.jar", uw, enf); got != corev1.FilePolicy_FILE_POLICY_UNSPECIFIED {
		t.Errorf("expected default, got %v", got)
	}
}

func TestResolveGroupsPriority(t *testing.T) {
	exclusion := []string{"mods/.index/"}
	verify := []string{"mods/"}
	enforced := []string{"config/anticheat/**"}
	writable := []string{"config/"}

	cases := []struct {
		path     string
		policy   corev1.FilePolicy
		excluded bool
		verified bool
	}{
		{"mods/.index/cache.bin", corev1.FilePolicy_FILE_POLICY_UNSPECIFIED, true, false},
		{"mods/a.jar", corev1.FilePolicy_FILE_POLICY_ENFORCED, false, true},
		{"config/anticheat/rules.toml", corev1.FilePolicy_FILE_POLICY_ENFORCED, false, false},
		{"config/options.json", corev1.FilePolicy_FILE_POLICY_USER_WRITABLE, false, false},
		{"mods/extra.bin", corev1.FilePolicy_FILE_POLICY_ENFORCED, false, true},
	}
	for _, c := range cases {
		policy, excluded, verified := ResolveGroups(c.path, exclusion, verify, enforced, writable)
		if policy != c.policy || excluded != c.excluded || verified != c.verified {
			t.Errorf("ResolveGroups(%q) = %v, %v, %v; want %v, %v, %v",
				c.path, policy, excluded, verified, c.policy, c.excluded, c.verified)
		}
	}
}

func TestExclusionWinsOverVerify(t *testing.T) {
	// Старшая группа молча побеждает: путь в обеих группах — исключён.
	policy, excluded, verified := ResolveGroups("mods/.index/x", []string{"mods/.index/"}, []string{"mods/"}, nil, nil)
	if !excluded || verified || policy != corev1.FilePolicy_FILE_POLICY_UNSPECIFIED {
		t.Fatalf("exclusion must win silently, got %v %v %v", policy, excluded, verified)
	}
}

func TestMatchAny(t *testing.T) {
	patterns := []string{"mods/.index/", "*.json"}
	if !MatchAny("mods/.index/cache.bin", patterns) {
		t.Fatal("prefix pattern must match")
	}
	if !MatchAny("pack.json", patterns) {
		t.Fatal("glob pattern must match")
	}
	if MatchAny("mods/a.jar", patterns) {
		t.Fatal("unrelated path must not match")
	}
	if MatchAny("mods/a.jar", nil) {
		t.Fatal("empty list must not match")
	}
}

func TestValidatePatternsAcceptsGroupSyntax(t *testing.T) {
	for _, pattern := range []string{"mods/", "mods/.index/**", "screenshots/*.png", "options.txt", "**/*.log"} {
		if err := ValidatePatterns("liveVerify", []string{pattern}); err != nil {
			t.Fatalf("pattern %q rejected: %v", pattern, err)
		}
	}
}

func TestValidatePatternsRejectsBrokenInput(t *testing.T) {
	cases := []struct {
		list   []string
		reason string
	}{
		{[]string{"  mods/  "}, "пробелы"},
		{[]string{""}, "пустой"},
		{[]string{"/abs/"}, "относительным"},
		{[]string{"a/../b/"}, "сегмент"},
		{[]string{"mods//x"}, "сегмент"},
		{[]string{".laminara/"}, "клиентское"},
		{[]string{"laminara.state.json"}, "клиентское"},
		{[]string{"mods\\x"}, "символы"},
		{[]string{"mods/", "mods/"}, "повторяется"},
	}
	for _, c := range cases {
		err := ValidatePatterns("liveVerify", c.list)
		if err == nil {
			t.Fatalf("list %v must be rejected", c.list)
		}
		if !strings.Contains(err.Error(), c.reason) {
			t.Fatalf("list %v: %v must mention %q", c.list, err, c.reason)
		}
	}
}
