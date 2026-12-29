#[derive(Debug, Clone)]
pub struct ModelParams {
    pub n_gpu_layers: i32,
    pub split_mode: llama_cpp::llama_split_mode,
    pub main_gpu: i32,
    pub tensor_split: Option<Vec<f32>>,
    pub vocab_only: bool,
    pub load_mode: Option<llama_cpp::llama_load_mode>,
    pub lazy_mode: llama_cpp::llama_lazy_mode,
    pub use_mmap: bool,
    pub use_direct_io: bool,
    pub use_mlock: bool,
    pub check_tensors: bool,
    pub use_extra_bufts: bool,
    pub no_host: bool,
    pub no_alloc: bool,
}

impl Default for ModelParams {
    fn default() -> Self {
        unsafe {
            let defaults = llama_cpp::llama_model_default_params();
            let (use_mmap, use_direct_io, use_mlock) = match defaults.load_mode {
                llama_cpp::llama_load_mode_LLAMA_LOAD_MODE_DIRECT_IO => (false, true, false),
                llama_cpp::llama_load_mode_LLAMA_LOAD_MODE_MMAP_MLOCK => (true, false, true),
                llama_cpp::llama_load_mode_LLAMA_LOAD_MODE_MLOCK => (false, false, true),
                llama_cpp::llama_load_mode_LLAMA_LOAD_MODE_MMAP
                | llama_cpp::llama_load_mode_LLAMA_LOAD_MODE_AUTO => (true, false, false),
                _ => (false, false, false),
            };
            Self {
                n_gpu_layers: defaults.n_gpu_layers,
                split_mode: defaults.split_mode,
                main_gpu: defaults.main_gpu,
                tensor_split: None,
                vocab_only: defaults.vocab_only,
                load_mode: None,
                lazy_mode: defaults.lazy_mode,
                use_mmap,
                use_direct_io,
                use_mlock,
                check_tensors: defaults.check_tensors,
                use_extra_bufts: defaults.use_extra_bufts,
                no_host: defaults.no_host,
                no_alloc: defaults.no_alloc,
            }
        }
    }
}

impl ModelParams {
    pub fn to_c_params(&self) -> llama_cpp::llama_model_params {
        unsafe {
            let mut params = llama_cpp::llama_model_default_params();
            params.n_gpu_layers = self.n_gpu_layers;
            params.split_mode = self.split_mode;
            params.main_gpu = self.main_gpu;

            if let Some(ts) = &self.tensor_split {
                params.tensor_split = ts.as_ptr();
            }

            params.vocab_only = self.vocab_only;
            params.load_mode = self.load_mode.unwrap_or_else(|| {
                if self.use_direct_io {
                    llama_cpp::llama_load_mode_LLAMA_LOAD_MODE_DIRECT_IO
                } else if self.use_mmap && self.use_mlock {
                    llama_cpp::llama_load_mode_LLAMA_LOAD_MODE_MMAP_MLOCK
                } else if self.use_mlock {
                    llama_cpp::llama_load_mode_LLAMA_LOAD_MODE_MLOCK
                } else if self.use_mmap {
                    llama_cpp::llama_load_mode_LLAMA_LOAD_MODE_MMAP
                } else {
                    llama_cpp::llama_load_mode_LLAMA_LOAD_MODE_NONE
                }
            });
            params.lazy_mode = self.lazy_mode;
            params.check_tensors = self.check_tensors;
            params.use_extra_bufts = self.use_extra_bufts;
            params.no_host = self.no_host;
            params.no_alloc = self.no_alloc;
            params
        }
    }
}
