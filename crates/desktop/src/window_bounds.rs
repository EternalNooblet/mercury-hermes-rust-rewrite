//! Stock desktop/electron/window-state.ts normal size calculation in macOS
//! logical points. Saved bounds belong to this Rust development instance.
use iced::{Point, Size, window::Position};
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSApplication,NSScreen,NSWindowStyleMask};
#[cfg(target_os = "macos")]
use objc2_foundation::MainThreadMarker;
use serde::{Deserialize,Serialize};
use std::path::Path;

#[derive(Serialize,Deserialize)]
struct Bounds {x:f64,y:f64,width:f64,height:f64}
impl Bounds{
    fn valid(&self)->bool{[self.x,self.y,self.width,self.height].into_iter().all(f64::is_finite)&&self.width>=400.&&self.height>=620.}
}
#[cfg(target_os = "macos")]
fn screens(main:MainThreadMarker)->Vec<Bounds>{
    let screens=NSScreen::screens(main);
    let top=screens.iter().next().map(|s|s.frame().size.height).unwrap_or(0.);
    screens.iter().map(|screen|{
        let r=screen.visibleFrame();
        Bounds{x:r.origin.x,y:top-r.origin.y-r.size.height,width:r.size.width,height:r.size.height}
    }).collect()
}
pub(super) fn initial(root:Option<&Path>,ui_scale:f32)->(Size,Position){
    #[cfg(target_os = "macos")]
    let areas = MainThreadMarker::new().map(screens).unwrap_or_default();
    #[cfg(not(target_os = "macos"))]
    let areas = [];
    initial_on_screens(root,&areas,ui_scale)
}
fn initial_on_screens(root:Option<&Path>,areas:&[Bounds],ui_scale:f32)->(Size,Position){
    let saved=root.and_then(|root|std::fs::File::open(root.join("desktop-window.json")).ok())
        .and_then(|file|serde_json::from_reader::<_,Bounds>(file).ok()).filter(Bounds::valid);
    if let Some(bounds)=saved && let Some(area)=areas.iter().find(|a|
        bounds.x+bounds.width>=a.x+48. && bounds.x<=a.x+a.width-48. && bounds.y>=a.y-1. && bounds.y<a.y+a.height-48.){
        // Stored frames are native points; the backend applies UI scale to the requested size.
        let size=Size::new((bounds.width.min(area.width)/f64::from(ui_scale)) as f32,
            (bounds.height.min(area.height)/f64::from(ui_scale)) as f32);
        return (size,Position::Specific(Point::new(bounds.x as f32,bounds.y as f32)));
    }
    if let Some(area)=areas.first(){
        let size=Size::new((area.width*0.88).round().clamp(1280.,1760.).min(area.width) as f32,
            (area.height*0.88).round().clamp(820.,1100.).min(area.height) as f32);
        return (size,Position::Centered);
    }
    (Size::new(1280.,820.),Position::Centered)
}
#[cfg(target_os = "macos")]
pub(super) fn save(root:&Path)->anyhow::Result<()>{
    let Some(main)=MainThreadMarker::new()else{return Ok(())};
    let Some(window)=NSApplication::sharedApplication(main).mainWindow()else{return Ok(())};
    if window.isZoomed() || window.styleMask().contains(NSWindowStyleMask::FullScreen){return Ok(());}
    let Some(primary)=NSScreen::screens(main).iter().next().map(|s|s.frame())else{return Ok(())};
    let rect=window.frame();
    let bounds=Bounds{x:rect.origin.x,y:primary.size.height-rect.origin.y-rect.size.height,width:rect.size.width,height:rect.size.height};
    if !bounds.valid(){return Ok(())}
    let mut tmp=tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut tmp,&bounds)?;tmp.as_file().sync_all()?;tmp.persist(root.join("desktop-window.json"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_frame_keeps_its_native_size_and_position_across_ui_scales() {
        let root = tempfile::tempdir().unwrap();
        let areas = [Bounds { x: -1920.0, y: 24.0, width: 1920.0, height: 1056.0 }];
        for scale in [0.9, 1.0, 1.25, 1.75] {
            let mut frame = Bounds { x: -1400.0, y: 120.0, width: 1000.0, height: 800.0 };
            for _ in 0..3 {
                serde_json::to_writer(std::fs::File::create(root.path().join("desktop-window.json")).unwrap(), &frame).unwrap();
                let (size, position) = initial_on_screens(Some(root.path()), &areas, scale);
                assert!(matches!(position, Position::Specific(point) if point == Point::new(-1400.0, 120.0)));
                // The native backend applies the selected scale when it opens the window.
                frame.width = f64::from(size.width * scale);
                frame.height = f64::from(size.height * scale);
                assert!((frame.width - 1000.0).abs() < 0.001);
                assert!((frame.height - 800.0).abs() < 0.001);
            }
        }
    }

    #[test]
    fn window_keeps_its_minimum_and_handles_its_own_close_request() {
        crate::interaction_tests::isolated_ui_test(|| {
            let settings = crate::window_settings(1.0);
            assert_eq!(settings.min_size, Some(Size::new(400.0, 620.0)));
            assert!(!settings.exit_on_close_request);
            assert!(settings.size.width > 0.0 && settings.size.height > 0.0);
        });
    }

    #[test]
    fn restore_requires_a_reachable_title_bar_on_one_screen() {
        let root = tempfile::tempdir().unwrap();
        let areas = [Bounds {
            x: 100.0,
            y: 70.0,
            width: 1500.0,
            height: 1000.0,
        }];
        let path = root.path().join("desktop-window.json");
        for (x, y, visible) in [
            (-653.0, 200.0, false),
            (-652.0, 200.0, true),
            (1552.0, 200.0, true),
            (1553.0, 200.0, false),
            (200.0, 68.0, false),
            (200.0, 69.0, true),
            (200.0, 1021.0, true),
            (200.0, 1022.0, false),
        ] {
            let saved = Bounds {
                x,
                y,
                width: 800.0,
                height: 700.0,
            };
            std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
            let (size, position) = initial_on_screens(Some(root.path()), &areas, 1.0);
            if visible {
                assert!(
                    matches!(position, Position::Specific(point) if point == Point::new(x as f32, y as f32))
                );
                assert_eq!(size, Size::new(800.0, 700.0));
            } else {
                assert!(
                    matches!(position, Position::Centered),
                    "unreachable frame at {x},{y}"
                );
            }
        }
    }

    #[test]
    fn restored_frame_is_clamped_before_ui_scaling() {
        let root = tempfile::tempdir().unwrap();
        let areas = [Bounds { x: 0.0, y: 24.0, width: 1366.0, height: 740.0 }];
        let frame = Bounds { x: 0.0, y: 24.0, width: 2000.0, height: 1000.0 };
        serde_json::to_writer(std::fs::File::create(root.path().join("desktop-window.json")).unwrap(), &frame).unwrap();
        let scale = 1.75;
        let (size, position) = initial_on_screens(Some(root.path()), &areas, scale);
        assert!(matches!(position, Position::Specific(point) if point == Point::new(0.0, 24.0)));
        assert!((size.width * scale - 1366.0).abs() < 0.001);
        assert!((size.height * scale - 740.0).abs() < 0.001);
    }
}
