use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Scope<Context> {
    Global,
    Context(Context),
}

#[derive(Clone, Copy)]
pub(crate) struct Key {
    code: KeyCode,
    modifiers: KeyModifiers,
}

impl Key {
    pub(crate) const fn control(character: char) -> Self {
        Self {
            code: KeyCode::Char(character),
            modifiers: KeyModifiers::CONTROL,
        }
    }

    fn matches(self, event: KeyEvent) -> bool {
        self.code == event.code && self.modifiers == event.modifiers
    }

    fn label(self) -> String {
        match self.code {
            KeyCode::Up => "↑".into(),
            KeyCode::Down => "↓".into(),
            KeyCode::Left => "←".into(),
            KeyCode::Right => "→".into(),
            KeyCode::Enter => "Enter".into(),
            KeyCode::Char(character) if self.modifiers == KeyModifiers::CONTROL => {
                format!("Ctrl+{}", character.to_ascii_uppercase())
            }
            code => code.to_string(),
        }
    }
}

impl From<KeyCode> for Key {
    fn from(code: KeyCode) -> Self {
        Self {
            code,
            modifiers: KeyModifiers::NONE,
        }
    }
}

struct Binding<Context, Action> {
    scope: Scope<Context>,
    keys: Vec<(Key, Action)>,
    hint: &'static str,
}

pub(crate) struct Registry<Context, Action> {
    bindings: Vec<Binding<Context, Action>>,
}

impl<Context: Copy + PartialEq, Action: Copy> Registry<Context, Action> {
    pub(crate) fn new() -> Self {
        Self {
            bindings: Vec::new(),
        }
    }

    /// Register keys with a shared hint, in display order.
    pub(crate) fn register(
        &mut self,
        scope: Scope<Context>,
        hint: &'static str,
        keys: impl IntoIterator<Item = (impl Into<Key>, Action)>,
    ) {
        self.bindings.push(Binding {
            scope,
            keys: keys
                .into_iter()
                .map(|(key, action)| (key.into(), action))
                .collect(),
            hint,
        });
    }

    /// Match a global binding or one in the active context, never a background context.
    pub(crate) fn resolve(&self, context: Context, event: KeyEvent) -> Option<Action> {
        if event.kind == KeyEventKind::Release {
            return None;
        }
        [Scope::Global, Scope::Context(context)]
            .into_iter()
            .flat_map(|scope| self.in_scope(scope))
            .flat_map(|binding| &binding.keys)
            .find_map(|&(key, action)| key.matches(event).then_some(action))
    }

    pub(crate) fn hints(&self, context: Context) -> impl Iterator<Item = (String, &'static str)> {
        self.in_scope(Scope::Context(context))
            .chain(self.in_scope(Scope::Global))
            .map(|binding| {
                let keys = binding.keys.iter().map(|(key, _)| key.label()).collect();
                (keys, binding.hint)
            })
    }

    fn in_scope(&self, scope: Scope<Context>) -> impl Iterator<Item = &Binding<Context, Action>> {
        self.bindings
            .iter()
            .filter(move |binding| binding.scope == scope)
    }
}
