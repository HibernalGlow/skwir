impl MetalRenderer {
    /// Encode straight into the host's IOSurface-backed texture. A retained
    /// uncommitted MTLCommandBuffer lets the host install its publication fence.
    ///
    /// # Safety
    /// `target` is a borrowed MTLTexture for this renderer's Metal device.
    pub unsafe fn encode_host_frame(
        &mut self,
        scene: &Scene,
        target: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void {
        use objc2_metal::MTLResource;
        let texture = unsafe { &*target.cast::<ProtocolObject<dyn MTLTexture>>() };
        if texture.pixelFormat() != MTLPixelFormat::BGRA8Unorm
            || texture.device().registryID() != self.device.registryID()
        {
            return ptr::null_mut();
        }
        let viewport = size(
            (texture.width() as i32).into(),
            (texture.height() as i32).into(),
        );
        match self.render_frame(scene, texture, viewport) {
            Ok(buffer) => Retained::into_raw(buffer).cast(),
            Err(error) => {
                log::error!("host frame encoding failed: {error:#}");
                ptr::null_mut()
            }
        }
    }
}
