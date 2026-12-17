package manifest

import (
	"bytes"
	"github.com/laminara/laminara/server/internal/atomicfile"

	"encoding/json"
	"os"
	"path/filepath"
)

const SettingsFileName = "laminara.settings.json"

var DefaultUserWritable = []string{
	"options.txt",
	"optionsof.txt",
	"optionsshaders.txt",
	"servers.dat",
	"servers.dat_old",
	"usercache.json",
	"config/",
	"saves/",
	"screenshots/",
	"logs/",
	"crash-reports/",
	"resourcepacks/",
	"shaderpacks/",
	"schematics/",
	"backups/",
	"journeymap/",
	".fabric/",
	".bobby/",
}

type Settings struct {
	UserWritable     []string     `json:"userWritable"`
	Enforced         []string     `json:"enforced"`
	VerifyExclusion  []string     `json:"verifyExclusion"`
	LiveVerify     []string     `json:"liveVerify"`
	ServerAddress    string       `json:"serverAddress"`
	Tagline          string       `json:"tagline,omitempty"`
	Description      string       `json:"description,omitempty"`
	Banner           string       `json:"banner,omitempty"`
	Cover            string       `json:"cover,omitempty"`
	Loader           string       `json:"loader"`
	Install          string       `json:"install,omitempty"`
	Compat           string       `json:"compat,omitempty"`
	CompatFiles      []string     `json:"compatFiles,omitempty"`
	JvmArgs          []string     `json:"jvmArgs,omitempty"`
	GameArgs         []string     `json:"gameArgs,omitempty"`
	Classpath        []string     `json:"classpath,omitempty"`
	ClasspathExclude []string     `json:"classpathExclude,omitempty"`
	MainClass        string       `json:"mainClass,omitempty"`
	Features         *FeatureSpec `json:"features,omitempty"`
}

type FeatureSpec struct {
	Groups []GroupSpec `json:"groups"`
}

type GroupSpec struct {
	ID          string       `json:"id"`
	Title       string       `json:"title"`
	Description string       `json:"description,omitempty"`
	Selection   string       `json:"selection"`
	Required    bool         `json:"required,omitempty"`
	Options     []OptionSpec `json:"options"`
}

type OptionSpec struct {
	ID             string      `json:"id"`
	Title          string      `json:"title"`
	Description    string      `json:"description,omitempty"`
	DefaultEnabled bool        `json:"defaultEnabled,omitempty"`
	Files          []string    `json:"files,omitempty"`
	Groups         []GroupSpec `json:"groups,omitempty"`
	Meta           *MetaSpec   `json:"meta,omitempty"`
	JvmArgs        []string    `json:"jvmArgs,omitempty"`
	GameArgs       []string    `json:"gameArgs,omitempty"`
	Classpath      []string    `json:"classpath,omitempty"`
}

type MetaSpec struct {
	Icon             string   `json:"icon,omitempty"`
	Badge            string   `json:"badge,omitempty"`
	Requires         []string `json:"requires,omitempty"`
	IncompatibleWith []string `json:"incompatibleWith,omitempty"`
}

func UpdateSettings(root string, apply func(*Settings)) error {
	settings, err := LoadSettings(root)
	if err != nil {
		return err
	}
	before, err := json.Marshal(settings)
	if err != nil {
		return err
	}
	apply(&settings)
	after, err := json.Marshal(settings)
	if err != nil {
		return err
	}
	path := filepath.Join(root, SettingsFileName)
	data, err := os.ReadFile(path)
	if err != nil && !os.IsNotExist(err) {
		return err
	}
	original := map[string]json.RawMessage{}
	if len(data) > 0 {
		if err := json.Unmarshal(data, &original); err != nil {
			return err
		}
	}
	oldFields, newFields := map[string]json.RawMessage{}, map[string]json.RawMessage{}
	if err := json.Unmarshal(before, &oldFields); err != nil {
		return err
	}
	if err := json.Unmarshal(after, &newFields); err != nil {
		return err
	}
	for key, value := range newFields {
		if !bytes.Equal(value, oldFields[key]) {
			original[key] = value
		}
	}
	for key := range oldFields {
		if _, ok := newFields[key]; !ok {
			delete(original, key)
		}
	}
	data, err = json.MarshalIndent(original, "", "  ")
	if err != nil {
		return err
	}
	return atomicfile.Write(filepath.Join(root, SettingsFileName), data, 0o644)
}

func SetLoader(root, loader string) error {
	return UpdateSettings(root, func(settings *Settings) { settings.Loader = loader })
}

func LoadSettings(root string) (Settings, error) {
	data, err := os.ReadFile(filepath.Join(root, SettingsFileName))
	if err != nil {
		if os.IsNotExist(err) {
			return Settings{}, nil
		}
		return Settings{}, err
	}
	var settings Settings
	if err := json.Unmarshal(data, &settings); err != nil {
		return Settings{}, err
	}
	return settings, nil
}

func EnsureDefaultSettings(root string) error {
	path := filepath.Join(root, SettingsFileName)
	if _, err := os.Stat(path); err == nil {
		return nil
	} else if !os.IsNotExist(err) {
		return err
	}
	settings := Settings{UserWritable: DefaultUserWritable, Enforced: []string{}, VerifyExclusion: []string{}, LiveVerify: []string{}, ServerAddress: ""}
	data, err := json.MarshalIndent(settings, "", "  ")
	if err != nil {
		return err
	}
	return atomicfile.Write(path, data, 0o644)
}
