use std::num::NonZeroU32;

use crate::{
    Matrix,
    error::BrushError,
    pipeline::{Pipeline, Vertex},
};
use glyph_brush::{
    BrushAction, DefaultSectionHasher, Extra, GlyphCruncher, Section, SectionGlyphIter,
    ab_glyph::{Font, FontArc, FontRef, InvalidFont, Rect},
};

/// Wrapper over [`glyph_brush::GlyphBrush`]. In charge of drawing text.
///
/// Used for queuing and rendering text with [`TextBrush::draw`].
pub struct TextBrush<F = FontArc, H = DefaultSectionHasher> {
    inner: glyph_brush::GlyphBrush<Vertex, Extra, F, H>,
    pipeline: Pipeline,
}

impl<F, H> TextBrush<F, H>
where
    F: Font + Sync,
    H: std::hash::BuildHasher,
{
    /// Queues section for drawing, processes all queued text and updates the
    /// inner vertex buffer, unless the text vertices remain unmodified when
    /// compared to the last frame.
    ///
    /// If utilizing *depth*, the `sections` list should have `Section`s ordered from
    /// furthest to closest. They will be drawn in the order they are given.
    ///
    /// - This method should be called every frame.
    ///
    /// If not called when required, the draw functions will continue drawing data from the
    /// inner vertex buffer meaning they will redraw old vertices.
    ///
    /// To learn about GPU texture caching, see
    /// [`caching behaviour`](https://docs.rs/glyph_brush/latest/glyph_brush/struct.GlyphBrush.html#caching-behaviour)
    #[inline]
    pub fn queue<'a, S, I: IntoIterator<Item = S>>(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        sections: I,
    ) -> Result<(), BrushError>
    where
        S: Into<std::borrow::Cow<'a, Section<'a>>>,
    {
        // Queue sections:
        for s in sections {
            self.inner.queue(s);
        }

        self.process_queued(device, queue)
    }

    /// Like [`queue`](#method.queue), but keeps the vertices of the earlier
    /// batches of this frame, so every batch can have its own
    /// [`draw`](#method.draw) call, for example with a different scissor rect.
    ///
    /// The first batch of a frame goes through [`queue`](#method.queue) and
    /// every later one through this method.
    #[inline]
    pub fn queue_append<'a, S, I: IntoIterator<Item = S>>(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        sections: I,
    ) -> Result<(), BrushError>
    where
        S: Into<std::borrow::Cow<'a, Section<'a>>>,
    {
        for s in sections {
            self.inner.queue(s);
        }

        self.process_queued_append(device, queue)
    }

    /// Queues a single section positioned by a custom layout, any type that
    /// implements [`glyph_brush::GlyphPositioner`]. Call
    /// [`process_queued`](#method.process_queued) once after all sections
    /// of the frame are queued. For more info, read about
    /// [`glyph_brush::GlyphBrush::queue_custom_layout`].
    #[inline]
    pub fn queue_custom_layout<'a, S, G>(&mut self, section: S, layout: &G)
    where
        S: Into<std::borrow::Cow<'a, Section<'a>>>,
        G: glyph_brush::GlyphPositioner,
    {
        self.inner.queue_custom_layout(section, layout);
    }

    /// Processes all queued sections and updates the inner vertex buffer.
    ///
    /// [`queue`](#method.queue) does this automatically. Sections queued with
    /// [`queue_custom_layout`](#method.queue_custom_layout) need an explicit call.
    #[inline]
    pub fn process_queued(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<(), BrushError> {
        self.process(device, queue, false)
    }

    /// Like [`process_queued`](#method.process_queued), but keeps the vertices
    /// of the earlier batches of this frame, see
    /// [`queue_append`](#method.queue_append).
    #[inline]
    pub fn process_queued_append(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<(), BrushError> {
        self.process(device, queue, true)
    }

    fn process(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        append: bool,
    ) -> Result<(), BrushError> {
        if !append {
            let max_image_dimension = device.limits().max_texture_dimension_2d;
            if let Some((width, height)) =
                self.pipeline.take_cache_growth(max_image_dimension)
            {
                self.pipeline.resize_texture(device, (width, height));
                self.inner.resize_texture(width, height);
            }
        }

        // Texture writes of an appending batch, applied after processing.
        let mut writes = Vec::new();

        // Process sections:
        loop {
            // Contains BrushAction enum which marks for
            // drawing or redrawing (using old data).
            let brush_action = self.inner.process_queued(
                |rect, data| {
                    if append {
                        writes.push((rect, data.to_vec()));
                    } else {
                        self.pipeline.update_texture(rect, data, queue);
                    }
                },
                Vertex::to_vertex,
            );

            match brush_action {
                Ok(action) => {
                    if append {
                        self.pipeline.update_texture_append(&writes, device, queue);
                    }

                    break match action {
                        BrushAction::Draw(vertices) => self
                            .pipeline
                            .update_vertex_buffer(vertices, device, queue, append),
                        BrushAction::ReDraw => self.pipeline.redraw(append),
                    };
                }

                Err(glyph_brush::BrushError::TextureTooSmall { suggested }) => {
                    if log::log_enabled!(log::Level::Warn) {
                        log::warn!(
                            "Resizing cache texture! This should be avoided \
                            by building TextBrush with BrushBuilder::initial_cache_size() \
                            and providing bigger cache texture dimensions."
                        );
                    }
                    // Texture resizing:
                    let max_image_dimension = device.limits().max_texture_dimension_2d;
                    let (width, height) = if suggested.0 > max_image_dimension
                        || suggested.1 > max_image_dimension
                    {
                        if self.inner.texture_dimensions().0 < max_image_dimension
                            || self.inner.texture_dimensions().1 < max_image_dimension
                        {
                            (max_image_dimension, max_image_dimension)
                        } else {
                            return Err(BrushError::TooBigCacheTexture(
                                max_image_dimension,
                            ));
                        }
                    } else {
                        suggested
                    };
                    self.pipeline.resize_texture(device, (width, height));
                    self.inner.resize_texture(width, height);
                    // The cache is empty again, these writes are stale.
                    writes.clear();
                }
            }
        }
        Ok(())
    }

    /// Returns a bounding box for the section glyphs calculated using each
    /// glyph's vertical & horizontal metrics. For more info, read about
    /// [`GlyphCruncher::glyph_bounds`].
    #[inline]
    pub fn glyph_bounds<'a, S>(&mut self, section: S) -> Option<Rect>
    where
        S: Into<std::borrow::Cow<'a, Section<'a>>>,
    {
        self.inner.glyph_bounds(section)
    }

    /// Like [`glyph_bounds`](#method.glyph_bounds) but positions glyphs
    /// with a custom layout, so measurements match custom layout drawing.
    /// For more info, read about [`GlyphCruncher::glyph_bounds_custom_layout`].
    #[inline]
    pub fn glyph_bounds_custom_layout<'a, S, G>(
        &mut self,
        section: S,
        layout: &G,
    ) -> Option<Rect>
    where
        S: Into<std::borrow::Cow<'a, Section<'a>>>,
        G: glyph_brush::GlyphPositioner,
    {
        self.inner.glyph_bounds_custom_layout(section, layout)
    }

    /// Returns an iterator over the `PositionedGlyph`s of the given section.
    #[inline]
    pub fn glyphs_iter<'a, 'b, S>(&'b mut self, section: S) -> SectionGlyphIter<'b>
    where
        S: Into<std::borrow::Cow<'a, Section<'a>>>,
    {
        self.inner.glyphs(section)
    }

    /// Returns the available fonts.
    ///
    /// The `FontId` corresponds to the index of the font data.
    pub fn fonts(&self) -> &[F] {
        self.inner.fonts()
    }

    /// Draws all sections queued with [`queue`](#method.queue) function.
    #[inline]
    pub fn draw(&self, rpass: &mut wgpu::RenderPass) {
        self.pipeline.draw(rpass)
    }

    /// Resizes the view matrix. Updates the default orthographic view matrix with
    /// provided dimensions and uses it for rendering.
    ///
    /// Run this function whenever the surface config is resized.
    /// **Surface** dimensions are most commonly *width* and *height*.
    ///
    /// **Matrix**:
    /// ```rust
    /// pub fn ortho(width: f32, height: f32) -> [[f32; 4]; 4] {
    ///     [
    ///         [2.0 / width, 0.0,          0.0, 0.0],
    ///         [0.0,        -2.0 / height, 0.0, 0.0],
    ///         [0.0,         0.0,          1.0, 0.0],
    ///         [-1.0,        1.0,          0.0, 1.0]
    ///     ]
    /// }
    /// ```
    #[inline]
    pub fn resize_view(&self, width: f32, height: f32, queue: &wgpu::Queue) {
        self.update_matrix(crate::ortho(width, height), queue);
    }

    /// Resizes the view. Updates text rendering matrix with the provided one.
    ///
    /// Use [`Self::resize_view()`] to update and replace the current render matrix
    /// with a default orthographic matrix.
    ///
    /// Feel free to use [`ortho()`] to create more complex matrices by yourself.
    #[inline]
    pub fn update_matrix<M>(&self, matrix: M, queue: &wgpu::Queue)
    where
        M: Into<Matrix>,
    {
        self.pipeline.update_matrix(matrix.into(), queue);
    }
}

/// Builder for [`TextBrush`].
#[non_exhaustive]
pub struct BrushBuilder<F, H = DefaultSectionHasher> {
    inner: glyph_brush::GlyphBrushBuilder<F, H>,
    depth_stencil: Option<wgpu::DepthStencilState>,
    multisample: wgpu::MultisampleState,
    multiview: Option<NonZeroU32>,
    matrix: Option<Matrix>,
}

impl BrushBuilder<()> {
    /// Creates a [`BrushBuilder`] with [`Font`].
    pub fn using_font<F: Font>(font: F) -> BrushBuilder<F> {
        BrushBuilder::using_fonts(vec![font])
    }

    /// Creates a [`BrushBuilder`] with font byte data.
    pub fn using_font_bytes(
        data: &[u8],
    ) -> Result<BrushBuilder<FontRef<'_>>, InvalidFont> {
        let font = FontRef::try_from_slice(data)?;
        Ok(BrushBuilder::using_fonts(vec![font]))
    }

    /// Creates a [`BrushBuilder`] with multiple fonts byte data.
    pub fn using_font_bytes_vec(
        data_vec: Vec<&[u8]>,
    ) -> Result<BrushBuilder<FontRef<'_>>, InvalidFont> {
        let fonts = data_vec
            .iter()
            .map(|data| FontRef::try_from_slice(data))
            .collect::<Result<Vec<FontRef>, InvalidFont>>()?;
        Ok(BrushBuilder::using_fonts(fonts))
    }

    /// Creates a [`BrushBuilder`] with multiple [`Font`].
    pub fn using_fonts<F: Font>(fonts: Vec<F>) -> BrushBuilder<F> {
        BrushBuilder {
            inner: glyph_brush::GlyphBrushBuilder::using_fonts(fonts),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            matrix: None,
        }
    }
}

impl<F, H> BrushBuilder<F, H>
where
    F: Font,
    H: std::hash::BuildHasher,
{
    // Default `BrushBuilder` functions:
    glyph_brush::delegate_glyph_brush_builder_fns!(inner);

    /// Sets the section hasher used to tell sections apart.
    ///
    /// Defaults to [`DefaultSectionHasher`], which is seeded per process, so
    /// the same sections hash to different values in two runs of the same
    /// program. Pass a hasher that is not seeded per process when a run has to
    /// draw the same pixels twice, for example when rendering frames to a file.
    ///
    /// Has to be delegated by hand rather than through
    /// `delegate_glyph_brush_builder_fns!`, since it changes the builder's
    /// hasher type.
    ///
    /// # Example
    /// ```
    /// # use wgpu_text::BrushBuilder;
    /// # use wgpu_text::glyph_brush::ab_glyph::FontArc;
    /// # fn x(font: FontArc) {
    /// type Fixed = std::hash::BuildHasherDefault<std::hash::DefaultHasher>;
    ///
    /// BrushBuilder::using_font(font).section_hasher(Fixed::default())
    /// # ;
    /// # }
    /// ```
    pub fn section_hasher<T: std::hash::BuildHasher>(
        self,
        section_hasher: T,
    ) -> BrushBuilder<F, T> {
        BrushBuilder {
            inner: self.inner.section_hasher(section_hasher),
            depth_stencil: self.depth_stencil,
            multisample: self.multisample,
            multiview: self.multiview,
            matrix: self.matrix,
        }
    }

    /// Uses the provided `matrix` when rendering.
    ///
    /// To update the render matrix use [`TextBrush::update_matrix()`].
    pub fn with_matrix<M>(mut self, matrix: M) -> Self
    where
        M: Into<Matrix>,
    {
        self.matrix = Some(matrix.into());
        self
    }

    /// Provide the `wgpu::MultisampleState` used by the inner pipeline.
    ///
    /// Defaults to value returned by [`wgpu::MultisampleState::default()`].
    pub fn with_multisample(mut self, multisample: wgpu::MultisampleState) -> Self {
        self.multisample = multisample;
        self
    }

    /// Provide the `multiview` attribute used by the inner pipeline.
    ///
    /// Defaults to `None`.
    pub fn with_multiview(mut self, multiview: NonZeroU32) -> Self {
        self.multiview = Some(multiview);
        self
    }

    /// Provide the *depth_stencil* if you are planning to utilize depth testing.
    ///
    /// For each section, depth can be set by modifying the z coordinate
    /// ([`glyph_brush::OwnedText::with_z()`]).
    ///
    /// `z` coordinate should be in range
    ///  [0.0, 1.0] not including 1.0.
    pub fn with_depth_stencil(
        mut self,
        depth_stencil: Option<wgpu::DepthStencilState>,
    ) -> BrushBuilder<F, H> {
        self.depth_stencil = depth_stencil;
        self
    }

    /// Whether the glyph cache spreads its work across all CPU cores on the
    /// global `rayon` pool. Defaults to `true`.
    pub fn with_multithread(mut self, multithread: bool) -> Self {
        self.inner = self.inner.multithread(multithread);
        self
    }

    /// Builds a [`TextBrush`] while consuming [`BrushBuilder`], for later drawing text
    /// onto a texture of the specified `render_width`, `render_height` and [`wgpu::TextureFormat`].
    ///
    /// If you are drawing a basic UI, you'd most likely want to be using
    /// [`wgpu::SurfaceConfiguration`]'s dimensions and texture format.
    pub fn build(
        self,
        device: &wgpu::Device,
        render_width: u32,
        render_height: u32,
        render_format: wgpu::TextureFormat,
    ) -> TextBrush<F, H> {
        let inner = self.inner.build();

        let matrix = self
            .matrix
            .unwrap_or_else(|| crate::ortho(render_width as f32, render_height as f32));

        let pipeline = Pipeline::new(
            device,
            render_format,
            self.depth_stencil,
            self.multisample,
            self.multiview,
            inner.texture_dimensions(),
            matrix,
        );

        TextBrush { inner, pipeline }
    }
}
