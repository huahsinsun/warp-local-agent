use warpui::elements::{ChildView, Container, Flex, MouseStateHandle, ParentElement as _, Text};
use warpui::ui_components::button::ButtonVariant;
use warpui::ui_components::components::{UiComponent, UiComponentStyles};
use warpui::{
    AppContext, Element, Entity, SingletonEntity as _, TypedActionView, View, ViewContext,
    ViewHandle,
};

use super::WarpAgentPageView;
use crate::ai::local_agent::{CredentialChange, ModelConfig, ModelEnvironment};
use crate::appearance::{Appearance, AppearanceEvent};
use crate::editor::{EditorView, SingleLineEditorOptions, TextOptions};
use crate::settings_view::editor_text_colors;
use crate::settings_view::settings_page::{
    CONTENT_FONT_SIZE, LocalOnlyIconState, SettingsWidget, ToggleState, render_body_item,
};

pub(super) struct LocalModelWidget {
    form: ViewHandle<LocalModelForm>,
    is_wsl: bool,
}

impl LocalModelWidget {
    pub(super) fn new(
        environment: ModelEnvironment,
        ctx: &mut ViewContext<WarpAgentPageView>,
    ) -> Self {
        Self {
            is_wsl: matches!(environment, ModelEnvironment::Wsl { .. }),
            form: ctx.add_typed_action_view(move |ctx| LocalModelForm::new(environment, ctx)),
        }
    }
}

impl SettingsWidget for LocalModelWidget {
    type View = WarpAgentPageView;

    fn search_terms(&self) -> &str {
        if self.is_wsl {
            "local agent WSL Linux Pi private model Qwen inference endpoint API key credentials"
        } else {
            "local agent Windows PowerShell Pi private model Qwen inference endpoint API key credentials"
        }
    }

    fn render(&self, _: &Self::View, _: &Appearance, _: &AppContext) -> Box<dyn Element> {
        ChildView::new(&self.form).finish()
    }
}

struct LocalModelForm {
    environment: ModelEnvironment,
    endpoint: ViewHandle<EditorView>,
    model: ViewHandle<EditorView>,
    key: ViewHandle<EditorView>,
    save: MouseStateHandle,
    remove_key: MouseStateHandle,
    saved_key: bool,
    status: Option<String>,
}

impl LocalModelForm {
    fn new(environment: ModelEnvironment, ctx: &mut ViewContext<Self>) -> Self {
        let (config, status) = match ModelConfig::load(&environment) {
            Ok(config) => (config, None),
            Err(problem) => (ModelConfig::default(), Some(problem.to_string())),
        };
        let endpoint = Self::editor(&config.endpoint, false, ctx);
        let model = Self::editor(&config.model, false, ctx);
        let saved_key = config.has_credential(&environment, ctx).unwrap_or_default();
        let key = Self::editor("", true, ctx);
        ctx.subscribe_to_model(&Appearance::handle(ctx), |view, _, event, ctx| {
            if matches!(event, AppearanceEvent::ThemeChanged) {
                let colors = editor_text_colors(Appearance::as_ref(ctx));
                for editor in [&view.endpoint, &view.model, &view.key] {
                    editor.update(ctx, |editor, ctx| {
                        editor.set_text_colors(colors.clone(), ctx)
                    });
                }
                ctx.notify();
            }
        });
        Self {
            environment,
            endpoint,
            model,
            key,
            save: MouseStateHandle::default(),
            remove_key: MouseStateHandle::default(),
            saved_key,
            status,
        }
    }

    fn editor(
        text: &str,
        is_password: bool,
        ctx: &mut ViewContext<Self>,
    ) -> ViewHandle<EditorView> {
        let appearance = Appearance::as_ref(ctx);
        let options = SingleLineEditorOptions {
            is_password,
            text: TextOptions {
                font_family_override: Some(appearance.ui_font_family()),
                text_colors_override: Some(editor_text_colors(appearance)),
                ..Default::default()
            },
            ..Default::default()
        };
        ctx.add_typed_action_view(|ctx| {
            let mut editor = EditorView::single_line(options, ctx);
            editor.set_buffer_text(text, ctx);
            editor
        })
    }
}

impl Entity for LocalModelForm {
    type Event = ();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalModelAction {
    Save,
    RemoveKey,
}

impl TypedActionView for LocalModelForm {
    type Action = LocalModelAction;

    fn handle_action(&mut self, action: &Self::Action, ctx: &mut ViewContext<Self>) {
        let result = match action {
            LocalModelAction::Save => {
                let config = ModelConfig {
                    endpoint: self.endpoint.as_ref(ctx).buffer_text(ctx),
                    model: self.model.as_ref(ctx).buffer_text(ctx),
                };
                let key = self.key.as_ref(ctx).buffer_text(ctx);
                let change = if key.is_empty() {
                    CredentialChange::Keep
                } else {
                    CredentialChange::Set(key.trim())
                };
                config
                    .save(&self.environment, change, ctx)
                    .map(|()| "Saved. New conversations use these model settings.")
            }
            LocalModelAction::RemoveKey => ModelConfig::load(&self.environment)
                .and_then(|config| config.save(&self.environment, CredentialChange::Remove, ctx))
                .map(|()| "Saved API key removed."),
        };
        self.status = Some(match result {
            Ok(status) => {
                self.key
                    .update(ctx, |editor, ctx| editor.set_buffer_text("", ctx));
                self.saved_key = ModelConfig::load(&self.environment)
                    .and_then(|config| config.has_credential(&self.environment, ctx))
                    .unwrap_or_default();
                status.to_owned()
            }
            Err(problem) => problem.to_string(),
        });
        ctx.notify();
    }
}

impl View for LocalModelForm {
    fn ui_name() -> &'static str {
        "LocalModelForm"
    }

    fn render(&self, ctx: &AppContext) -> Box<dyn Element> {
        let appearance = Appearance::as_ref(ctx);
        let ui = appearance.ui_builder();
        let mut fields = Flex::column().with_child(
            Text::new(
                self.environment.label(),
                appearance.ui_font_family(),
                CONTENT_FONT_SIZE,
            )
            .with_color(appearance.theme().foreground().into())
            .finish(),
        );
        for (label, editor, description) in [
            (
                "Model endpoint",
                &self.endpoint,
                Some("Base URL of the OpenAI-compatible API."),
            ),
            ("Model ID", &self.model, None),
            (
                "API key",
                &self.key,
                Some("Optional. Leave blank to keep the saved key for this endpoint."),
            ),
        ] {
            let input = ui
                .text_input(editor.clone())
                .with_style(UiComponentStyles {
                    width: Some(310.),
                    ..Default::default()
                })
                .build()
                .finish();
            fields.add_child(render_body_item::<LocalModelAction>(
                label.into(),
                None,
                LocalOnlyIconState::Hidden,
                ToggleState::Enabled,
                appearance,
                input,
                description.map(str::to_owned),
            ));
        }
        let save = ui
            .button(ButtonVariant::Accent, self.save.clone())
            .with_text_label("Save".to_owned())
            .build()
            .on_click(|ctx, _, _| ctx.dispatch_typed_action(LocalModelAction::Save))
            .finish();
        let mut buttons = Flex::row().with_child(save);
        if self.saved_key {
            let remove = ui
                .button(ButtonVariant::Secondary, self.remove_key.clone())
                .with_text_label("Remove saved key".to_owned())
                .build()
                .on_click(|ctx, _, _| ctx.dispatch_typed_action(LocalModelAction::RemoveKey))
                .finish();
            buttons.add_child(Container::new(remove).with_margin_left(8.).finish());
        }
        fields.add_child(
            Container::new(buttons.finish())
                .with_margin_top(12.)
                .finish(),
        );
        if let Some(status) = &self.status {
            let status = Text::new(
                status.clone(),
                appearance.ui_font_family(),
                CONTENT_FONT_SIZE,
            )
            .with_color(appearance.theme().foreground().into())
            .soft_wrap(true)
            .finish();
            fields.add_child(Container::new(status).with_margin_top(8.).finish());
        }
        fields.finish()
    }
}
