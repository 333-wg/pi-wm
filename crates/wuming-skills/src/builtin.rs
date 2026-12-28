pub struct BuiltinSkillResource {
    pub rel_path: &'static str,
    pub content: &'static str,
}

pub struct BuiltinSkillSpec {
    pub id: &'static str,
    pub raw_skill_md: &'static str,
    pub resources: &'static [BuiltinSkillResource],
}

pub const BUILTIN_SKILL_VERSION: &str = "1.0.0";

pub const BUILTIN_SKILLS: &[BuiltinSkillSpec] = &[
    BuiltinSkillSpec {
        id: "code-change",
        raw_skill_md: include_str!("../builtin-skills/code-change/SKILL.md"),
        resources: &[],
    },
    BuiltinSkillSpec {
        id: "code-review",
        raw_skill_md: include_str!("../builtin-skills/code-review/SKILL.md"),
        resources: &[],
    },
    BuiltinSkillSpec {
        id: "pi-dive",
        raw_skill_md: include_str!("../builtin-skills/pi-dive/SKILL.md"),
        resources: &[],
    },
    BuiltinSkillSpec {
        id: "debug",
        raw_skill_md: include_str!("../builtin-skills/debug/SKILL.md"),
        resources: &[],
    },
    BuiltinSkillSpec {
        id: "research",
        raw_skill_md: include_str!("../builtin-skills/research/SKILL.md"),
        resources: &[],
    },
    BuiltinSkillSpec {
        id: "run-app",
        raw_skill_md: include_str!("../builtin-skills/run-app/SKILL.md"),
        resources: &[],
    },
    BuiltinSkillSpec {
        id: "skill-authoring",
        raw_skill_md: include_str!("../builtin-skills/skill-authoring/SKILL.md"),
        resources: &[BuiltinSkillResource {
            rel_path: "references/project-launch.md",
            content: include_str!(
                "../builtin-skills/skill-authoring/references/project-launch.md"
            ),
        }],
    },
    BuiltinSkillSpec {
        id: "team",
        raw_skill_md: include_str!("../builtin-skills/team/SKILL.md"),
        resources: &[],
    },
    BuiltinSkillSpec {
        id: "verify-app",
        raw_skill_md: include_str!("../builtin-skills/verify-app/SKILL.md"),
        resources: &[],
    },
];

pub fn find_builtin_skill(id: &str) -> Option<&'static BuiltinSkillSpec> {
    BUILTIN_SKILLS.iter().find(|s| s.id == id)
}

pub fn read_builtin_resource(id: &str, rel_path: &str) -> Option<&'static str> {
    let norm = rel_path.replace('\\', "/");
    find_builtin_skill(id)?
        .resources
        .iter()
        .find(|r| r.rel_path == norm)
        .map(|r| r.content)
}
