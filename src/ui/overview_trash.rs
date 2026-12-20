use std::cell::RefCell;
use std::collections::HashMap;
use std::f64::consts::TAU;
use std::rc::Rc;

use niri_config::Config;
use ordered_float::NotNan;
use pangocairo::cairo::{self, ImageSurface, LineCap};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::utils::RescaleRenderElement;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::output::Output;
use smithay::utils::{Logical, Point, Transform};

use crate::animation::{Animation, Clock};
use crate::layout::OverviewTrashPlacement;
use crate::niri_render_elements;
use crate::render_helpers::primary_gpu_texture::PrimaryGpuTextureRenderElement;
use crate::render_helpers::renderer::NiriRenderer;
use crate::render_helpers::texture::{TextureBuffer, TextureRenderElement};
use crate::utils::{output_size, to_physical_precise_round};

const SIZE: i32 = 72;
const MARGIN: i32 = 40;
const BORDER: i32 = 2;
const HOVER_SCALE: f64 = 1.2;

/// Drop target at the bottom of the overview that closes windows dragged into it.
pub struct OverviewTrash {
    state: State,
    output: Option<Output>,
    hover: Animation,
    buffers: RefCell<HashMap<NotNan<f64>, Option<TextureBuffer<GlesTexture>>>>,

    clock: Clock,
    config: Rc<RefCell<Config>>,
}

niri_render_elements! {
    OverviewTrashRenderElement => {
        Texture = RescaleRenderElement<PrimaryGpuTextureRenderElement>,
    }
}

enum State {
    Hidden,
    Showing(Animation),
    Shown,
    Hiding(Animation),
}

impl OverviewTrash {
    pub fn new(clock: Clock, config: Rc<RefCell<Config>>) -> Self {
        let hover = Animation::new(
            clock.clone(),
            0.,
            0.,
            0.,
            config.borrow().animations.window_movement.0,
        );

        Self {
            state: State::Hidden,
            output: None,
            hover,
            buffers: RefCell::new(HashMap::new()),
            clock,
            config,
        }
    }

    fn animation(&self, from: f64, to: f64) -> Animation {
        let c = self.config.borrow();
        Animation::new(
            self.clock.clone(),
            from,
            to,
            0.,
            c.animations.window_movement.0,
        )
    }

    fn value(&self) -> f64 {
        match &self.state {
            State::Hidden => 0.,
            State::Showing(anim) | State::Hiding(anim) => anim.value(),
            State::Shown => 1.,
        }
    }

    pub fn open(&mut self, output: &Output) {
        if self.output.as_ref() != Some(output) {
            self.output = Some(output.clone());
            self.state = State::Showing(self.animation(0., 1.));
            self.hover = self.animation(0., 0.);
            return;
        }

        if matches!(self.state, State::Hidden | State::Hiding(_)) {
            self.state = State::Showing(self.animation(self.value(), 1.));
        }
    }

    pub fn close(&mut self) -> bool {
        if !self.is_open() {
            return false;
        }

        self.state = State::Hiding(self.animation(self.value(), 0.));
        true
    }

    pub fn is_open(&self) -> bool {
        matches!(self.state, State::Showing(_) | State::Shown)
    }

    pub fn set_hovered(&mut self, hovered: bool) {
        let to = if hovered { 1. } else { 0. };
        if self.hover.to() != to {
            self.hover = self.animation(self.hover.value(), to);
        }
    }

    fn scale(&self) -> f64 {
        1. + (HOVER_SCALE - 1.) * self.hover.value()
    }

    fn center(&self, output: &Output) -> Point<f64, Logical> {
        let output_size = output_size(output);
        let size = f64::from(SIZE);

        let shown_y = output_size.h - f64::from(MARGIN) - size / 2.;
        let hidden_y = output_size.h + size;
        let y = hidden_y + (shown_y - hidden_y) * self.value();

        Point::from((output_size.w / 2., y))
    }

    /// Returns whether `pos` on `output` is over the open trash.
    pub fn contains(&self, output: &Output, pos: Point<f64, Logical>) -> bool {
        if !self.is_open() || self.output.as_ref() != Some(output) {
            return false;
        }

        let radius = f64::from(SIZE) / 2. * self.scale();
        let d = pos - self.center(output);
        d.x * d.x + d.y * d.y <= radius * radius
    }

    /// Returns where the layout should put a window inside the trash.
    pub fn placement(&self) -> Option<OverviewTrashPlacement> {
        let output = self.output.as_ref()?;

        let progress = self.hover.clamped_value().clamp(0., 1.);
        if matches!(self.state, State::Hidden) && progress == 0. {
            return None;
        }

        Some(OverviewTrashPlacement {
            output: output.clone(),
            center: self.center(output),
            progress,
            hovered: self.hover.to() == 1.,
        })
    }

    pub fn advance_animations(&mut self) {
        match &mut self.state {
            State::Hidden => (),
            State::Showing(anim) => {
                if anim.is_done() {
                    self.state = State::Shown;
                }
            }
            State::Shown => (),
            State::Hiding(anim) => {
                if anim.is_clamped_done() {
                    self.state = State::Hidden;
                }
            }
        }
    }

    pub fn are_animations_ongoing(&self) -> bool {
        matches!(self.state, State::Showing(_) | State::Hiding(_)) || !self.hover.is_done()
    }

    pub fn render_output<R: NiriRenderer>(
        &self,
        renderer: &mut R,
        output: &Output,
        push: &mut dyn FnMut(OverviewTrashRenderElement),
    ) {
        if matches!(self.state, State::Hidden) || self.output.as_ref() != Some(output) {
            return;
        }

        let _span = tracy_client::span!("OverviewTrash::render_output");

        let scale = output.current_scale().fractional_scale();

        let mut buffers = self.buffers.borrow_mut();
        let buffer = buffers
            .entry(NotNan::new(scale).unwrap())
            .or_insert_with(|| render_trash(renderer.as_gles_renderer(), scale).ok());
        let Some(buffer) = buffer.clone() else {
            return;
        };

        let center = self.center(output);
        let location = center - buffer.logical_size().to_point().downscale(2.);
        let location = location.to_physical_precise_round(scale).to_logical(scale);

        let elem = TextureRenderElement::from_texture_buffer(
            buffer,
            location,
            1.,
            None,
            None,
            Kind::Unspecified,
        );
        let elem = PrimaryGpuTextureRenderElement(elem);
        let elem = RescaleRenderElement::from_element(
            elem,
            center.to_physical_precise_round(scale),
            self.scale(),
        );
        push(elem.into());
    }
}

fn render_trash(
    renderer: &mut GlesRenderer,
    scale: f64,
) -> anyhow::Result<TextureBuffer<GlesTexture>> {
    let _span = tracy_client::span!("overview_trash::render_trash");

    // Render at the hovered size so that the trash stays sharp as it grows.
    let scale = scale * HOVER_SCALE;
    let size: i32 = to_physical_precise_round(scale, SIZE);
    let c = f64::from(size) / 2.;

    let surface = ImageSurface::create(cairo::Format::ARgb32, size, size)?;
    let cr = cairo::Context::new(&surface)?;

    let border_width = f64::from(BORDER) * scale;

    cr.arc(c, c, c - border_width / 2., 0., TAU);
    cr.set_source_rgb(0.1, 0.1, 0.1);
    cr.fill_preserve()?;
    cr.set_source_rgb(0.3, 0.3, 0.3);
    cr.set_line_width(border_width);
    cr.stroke()?;

    let arm = c * 0.18;
    cr.move_to(c - arm, c - arm);
    cr.line_to(c + arm, c + arm);
    cr.move_to(c + arm, c - arm);
    cr.line_to(c - arm, c + arm);
    cr.set_source_rgb(1., 1., 1.);
    cr.set_line_width(c * 0.08);
    cr.set_line_cap(LineCap::Round);
    cr.stroke()?;
    drop(cr);

    let data = surface.take_data().unwrap();
    let buffer = TextureBuffer::from_memory(
        renderer,
        &data,
        Fourcc::Argb8888,
        (size, size),
        false,
        scale,
        Transform::Normal,
        Vec::new(),
    )?;

    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use smithay::output::{Mode, PhysicalProperties, Subpixel};

    use super::*;

    #[test]
    fn show_hover_hide() {
        let output = Output::new(
            String::from("output"),
            PhysicalProperties {
                size: (1280, 720).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        );
        let mode = Mode {
            size: (1280, 720).into(),
            refresh: 60000,
        };
        output.change_current_state(Some(mode), None, None, None);

        let mut clock = Clock::default();
        clock.set_complete_instantly(true);
        let mut trash = OverviewTrash::new(clock, Default::default());
        let center = Point::from((640., 644.));

        assert!(trash.placement().is_none());

        trash.open(&output);
        trash.advance_animations();
        assert!(trash.contains(&output, center));
        assert!(!trash.contains(&output, Point::from((640., 500.))));
        assert_eq!(trash.placement().unwrap().center, center);

        // A window dropped inside stays with the trash as it slides away.
        trash.set_hovered(true);
        trash.close();
        trash.advance_animations();
        assert!(!trash.contains(&output, center));
        assert!(trash.placement().unwrap().center.y > 720.);

        trash.set_hovered(false);
        trash.advance_animations();
        assert!(trash.placement().is_none());
    }
}
