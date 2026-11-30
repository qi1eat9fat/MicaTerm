//! Agent › Agent 命令（Agent CLI 工单 07）：下拉选择本机检测到的 Agent 命令
//! （Claude Code、Codex、Antigravity CLI），每项带对应品牌图标以示区分；留空是自动检测。
//! 每次改动立刻写进设置。

use std::ffi::OsString;

use gpui_kit::component::{Icon, menu::DropdownMenu as _};
use gpui_kit::*;

use super::SettingsStore;
use super::controls::{MenuIcon, SelectBox, field_box, menu_option_with_icon};
use super::pages::WIDE_WIDTH;
use crate::agent::{
    AgentProgram, agent_icon_path, agent_program_on, detected_agent_programs_on,
};
use crate::app::CatalogIcon;
use crate::cli::AgentKind;
use crate::i18n::t;
use crate::theme::{Tokens, TypeScale, space};

/// 下拉里的一条选项。
#[derive(Clone)]
struct AgentOption {
    /// 写进 `settings.cli.agent_command` 的值；`None` 是自动检测。
    value: Option<String>,
    /// 显示文字。
    label: SharedString,
    /// 前导图标。
    icon: Option<MenuIcon>,
}

/// Agent 命令下拉选择器：后台扫描本机可用的 Agent 命令，按检测结果列出选项。
pub struct AgentCommandEditor {
    store: Entity<SettingsStore>,
    /// 本机检测到的所有 Agent；后台扫描完成前是 `None`。
    detected: Option<Vec<AgentProgram>>,
    _subscription: Subscription,
    _scan: Task<()>,
}

impl AgentCommandEditor {
    pub fn new(
        store: Entity<SettingsStore>,
        agent_path: Option<OsString>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.observe(&store, |_, _, cx| cx.notify());
        // 在 PATH 和已知安装目录里找要看文件系统，放到后台。
        let scan = cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move { detected_agent_programs_on(agent_path.as_deref()) })
                .await;
            this.update(cx, |this, cx| {
                this.detected = Some(found);
                cx.notify();
            })
            .ok();
        });
        Self {
            store,
            detected: None,
            _subscription: subscription,
            _scan: scan,
        }
    }

    fn choose(&self, command: Option<String>, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.update(|settings| settings.cli.agent_command = command, cx)
        });
    }

    /// 自动检测那一项的文字。
    fn automatic_label(&self) -> SharedString {
        match &self.detected {
            None => t!("settings.cli.agent_command_detecting"),
            Some(found) => match found.first() {
                Some(program) if program.bundled => {
                    t!("settings.cli.agent_command_found_desktop")
                }
                Some(program) => t!(
                    "settings.cli.agent_command_found",
                    command = program.name.as_ref()
                ),
                None => t!("settings.cli.agent_command_none"),
            },
        }
    }

    /// 列出所有可选项（第 0 项是自动检测，后面是本机检测到的 Agent；如果设置里已有自定义命令，
    /// 保留在末尾不丢掉）以及当前选中的下标。
    fn options(&self, stored: Option<&str>) -> (Vec<AgentOption>, usize) {
        let mut items = vec![AgentOption {
            value: None,
            label: self.automatic_label(),
            icon: Some(MenuIcon::Catalog(CatalogIcon::Sparkles)),
        }];
        for program in self.detected.iter().flatten() {
            items.push(AgentOption {
                value: Some(program.command.clone()),
                label: program_option_label(program),
                icon: agent_menu_icon(program.kind),
            });
        }
        let Some(saved) = stored.map(str::trim).filter(|s| !s.is_empty()) else {
            return (items, 0);
        };
        if let Some(index) = items
            .iter()
            .position(|item| item.value.as_deref() == Some(saved))
        {
            return (items, index);
        }
        // 兼容历史配置文件里手写过的命令（带参数、自定义程序、或当时选的 Agent 后来卸载了）。
        let kind = agent_program_on(Some(saved), Some(std::ffi::OsStr::new("")))
            .and_then(|program| program.kind);
        let icon = agent_menu_icon(kind).or(Some(MenuIcon::Catalog(CatalogIcon::Terminal)));
        items.push(AgentOption {
            value: Some(saved.to_string()),
            label: saved.to_string().into(),
            icon,
        });
        let last = items.len() - 1;
        (items, last)
    }
}

fn program_option_label(program: &AgentProgram) -> SharedString {
    if program.bundled {
        t!(
            "settings.cli.agent_command_desktop_option",
            name = program.name.as_ref()
        )
    } else if let Some(cli) = program.cli_name() {
        format!("{} ({cli})", program.name).into()
    } else {
        program.name.clone()
    }
}

/// 三个内置 Agent 对应的下拉图标和品牌色。
fn agent_menu_icon(kind: Option<AgentKind>) -> Option<MenuIcon> {
    let kind = kind?;
    let path = agent_icon_path(kind)?;
    let color = match kind {
        AgentKind::ClaudeCode => Some(0xd97757),
        AgentKind::Codex => None,
        AgentKind::Antigravity => Some(0x3186ff),
        AgentKind::Generic => None,
    };
    Some(MenuIcon::Brand { path, color })
}

/// 设置里存的命令，`None` 是自动检测。
fn stored(store: &Entity<SettingsStore>, cx: &App) -> Option<String> {
    store.read(cx).settings().cli.agent_command
}

impl Render for AgentCommandEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Tokens::current(cx);
        let scale = TypeScale::current(cx);
        let current_stored = stored(&self.store, cx);
        let (options, selected) = self.options(current_stored.as_deref());
        let current = options[selected].clone();
        let editor = cx.entity().downgrade();

        let base = field_box(div().id("agent-command"), &tokens)
            .text_size(scale.sm)
            .line_height(px(16.))
            .aria_label(current.label.clone())
            .flex()
            .items_center()
            .justify_between()
            .gap(space::SPACE_6)
            .w(WIDE_WIDTH)
            .cursor_pointer()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::SPACE_6)
                    .min_w_0()
                    .flex_1()
                    .children(current.icon.map(|icon| icon.render(&tokens)))
                    .child(div().min_w_0().truncate().child(current.label.clone())),
            )
            .child(
                Icon::new(CatalogIcon::ChevronDown)
                    .size(px(14.))
                    .flex_none()
                    .text_color(tokens.st_dim),
            );

        SelectBox::new(base).dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
            for (index, option) in options.iter().enumerate() {
                if index == 1 {
                    menu = menu.separator();
                }
                let editor = editor.clone();
                let value = option.value.clone();
                menu = menu.item(menu_option_with_icon(
                    index,
                    option.label.clone(),
                    option.icon,
                    selected == index,
                    move |_, cx| {
                        editor
                            .update(cx, |editor, cx| editor.choose(value.clone(), cx))
                            .ok();
                    },
                ));
            }
            menu.scrollable(true).max_h(px(320.))
        })
    }
}
