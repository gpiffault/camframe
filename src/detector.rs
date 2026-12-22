use anyhow::{Context, Result};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use std::io::Cursor;
use tract_onnx::prelude::*;
use tract_onnx::tract_hir::internal::DimLike;

const MODEL_BYTES: &[u8] = include_bytes!("../assets/version-RFB-320.onnx");
const INPUT_W: u32 = 320;
const INPUT_H: u32 = 240;
const NMS_IOU_THRESHOLD: f32 = 0.35;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FaceBox {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub score: f32,
}

impl FaceBox {
    pub fn area(&self) -> f32 {
        (self.x2 - self.x1).max(0.0) * (self.y2 - self.y1).max(0.0)
    }

    pub fn iou(&self, other: &Self) -> f32 {
        let ix1 = self.x1.max(other.x1);
        let iy1 = self.y1.max(other.y1);
        let ix2 = self.x2.min(other.x2);
        let iy2 = self.y2.min(other.y2);
        let inter = (ix2 - ix1).max(0.0) * (iy2 - iy1).max(0.0);
        if inter <= 0.0 {
            return 0.0;
        }
        let union = self.area() + other.area() - inter;
        if union <= 0.0 {
            0.0
        } else {
            inter / union
        }
    }
}

pub struct FaceDetector {
    model: std::sync::Arc<TypedRunnableModel>,
    scores_idx: usize,
    boxes_idx: usize,
    resizer: Resizer,
    resized_buf: Image<'static>,
    tensor_data: Vec<f32>,
}

impl FaceDetector {
    pub fn new() -> Result<Self> {
        let mut cursor = Cursor::new(MODEL_BYTES);
        let model = tract_onnx::onnx()
            .model_for_read(&mut cursor)
            .context("Failed to parse embedded UltraFace ONNX model")?
            .with_input_fact(
                0,
                InferenceFact::dt_shape(
                    f32::datum_type(),
                    tvec!(1usize, 3, INPUT_H as usize, INPUT_W as usize),
                ),
            )
            .context("Failed to set UltraFace input shape")?
            .into_optimized()
            .context("Failed to optimize UltraFace graph")?
            .into_runnable()
            .context("Failed to compile runnable UltraFace model")?;

        let mut scores_idx = None;
        let mut boxes_idx = None;
        for idx in 0..model.model().outputs.len() {
            let fact = model.model().output_fact(idx)?;
            let last_dim = fact.shape.iter().last().and_then(|d| d.to_usize().ok());
            match last_dim {
                Some(2) => scores_idx = Some(idx),
                Some(4) => boxes_idx = Some(idx),
                _ => {}
            }
        }

        let scores_idx =
            scores_idx.context("Could not find UltraFace scores output (last dim == 2)")?;
        let boxes_idx =
            boxes_idx.context("Could not find UltraFace boxes output (last dim == 4)")?;

        Ok(Self {
            model,
            scores_idx,
            boxes_idx,
            resizer: Resizer::new(),
            resized_buf: Image::new(INPUT_W, INPUT_H, PixelType::U8x3),
            tensor_data: vec![0.0f32; (3 * INPUT_W * INPUT_H) as usize],
        })
    }

    pub fn output_indices(&self) -> (usize, usize) {
        (self.scores_idx, self.boxes_idx)
    }

    pub fn detect(
        &mut self,
        rgb: &[u8],
        width: u32,
        height: u32,
        threshold: f32,
    ) -> Result<Vec<FaceBox>> {
        let src = ImageRef::new(width, height, rgb, PixelType::U8x3)
            .context("Invalid source RGB buffer for face detection")?;
        let options =
            ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
        self.resizer
            .resize(&src, &mut self.resized_buf, &options)
            .context("Failed to resize frame for face detection")?;

        let pixels = self.resized_buf.buffer();
        let plane_size = (INPUT_W * INPUT_H) as usize;
        let (r_plane, rest) = self.tensor_data.split_at_mut(plane_size);
        let (g_plane, b_plane) = rest.split_at_mut(plane_size);

        for i in 0..plane_size {
            let base = i * 3;
            r_plane[i] = (pixels[base] as f32 - 127.0) / 128.0;
            g_plane[i] = (pixels[base + 1] as f32 - 127.0) / 128.0;
            b_plane[i] = (pixels[base + 2] as f32 - 127.0) / 128.0;
        }

        let input: Tensor = tract_onnx::tract_core::ndarray::Array4::from_shape_vec(
            (1, 3, INPUT_H as usize, INPUT_W as usize),
            std::mem::take(&mut self.tensor_data),
        )
        .context("Failed to build input tensor")?
        .into();

        let outputs = self.model.run(tvec!(input.into()));
        // Reclaim backing vector if possible; otherwise allocate a fresh buffer.
        self.tensor_data = vec![0.0f32; 3 * plane_size];

        let outputs = outputs.context("UltraFace inference failed")?;
        let scores = outputs[self.scores_idx].to_plain_array_view::<f32>()?;
        let boxes = outputs[self.boxes_idx].to_plain_array_view::<f32>()?;

        let scores_slice = scores.as_slice().context("Non-contiguous scores tensor")?;
        let boxes_slice = boxes.as_slice().context("Non-contiguous boxes tensor")?;

        let num_anchors = scores_slice.len() / 2;
        let mut candidates = Vec::new();
        for i in 0..num_anchors {
            let face_score = scores_slice[i * 2 + 1];
            if face_score < threshold {
                continue;
            }
            let b = i * 4;
            let x1 = boxes_slice[b].clamp(0.0, 1.0);
            let y1 = boxes_slice[b + 1].clamp(0.0, 1.0);
            let x2 = boxes_slice[b + 2].clamp(0.0, 1.0);
            let y2 = boxes_slice[b + 3].clamp(0.0, 1.0);
            if x2 > x1 + 0.01 && y2 > y1 + 0.01 {
                candidates.push(FaceBox {
                    x1,
                    y1,
                    x2,
                    y2,
                    score: face_score,
                });
            }
        }

        Ok(nms(candidates, NMS_IOU_THRESHOLD))
    }
}

fn nms(mut boxes: Vec<FaceBox>, iou_threshold: f32) -> Vec<FaceBox> {
    boxes.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut kept = Vec::new();
    for candidate in boxes {
        if kept
            .iter()
            .all(|existing: &FaceBox| candidate.iou(existing) <= iou_threshold)
        {
            kept.push(candidate);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_embedded_model_and_runs_on_synthetic_frame() {
        let mut detector = FaceDetector::new().expect("load embedded UltraFace model");
        let (scores_idx, boxes_idx) = detector.output_indices();
        assert_ne!(scores_idx, boxes_idx);

        let rgb = vec![128u8; (INPUT_W * INPUT_H * 3) as usize];
        let faces = detector
            .detect(&rgb, INPUT_W, INPUT_H, 0.7)
            .expect("run detection");
        assert!(faces.is_empty());
    }

    #[test]
    fn nms_suppresses_overlapping_lower_score_box() {
        let a = FaceBox {
            x1: 0.2,
            y1: 0.2,
            x2: 0.5,
            y2: 0.5,
            score: 0.9,
        };
        let b = FaceBox {
            x1: 0.22,
            y1: 0.21,
            x2: 0.52,
            y2: 0.51,
            score: 0.75,
        };
        let c = FaceBox {
            x1: 0.7,
            y1: 0.2,
            x2: 0.9,
            y2: 0.5,
            score: 0.8,
        };
        let kept = nms(vec![b, c, a], 0.35);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].score, 0.9);
        assert_eq!(kept[1].score, 0.8);
    }
}
