//! When to use the brightness of HDR screens.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Hdr {
    /// For shaders that make use of it.
    #[default]
    Automatic,
    Off,
    /// For every shader, whose white is then as bright as chosen.
    On,
}

impl Hdr {
    pub fn is_wanted(self, by_shader: bool) -> bool {
        match self {
            Self::Automatic => by_shader,
            Self::Off => false,
            Self::On => true,
        }
    }
}
