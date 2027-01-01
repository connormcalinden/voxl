//! Small symbolic marks in the row's foreground colour.
use gtk::prelude::*;
use std::f64::consts::TAU;

pub(super) fn icon(os: Option<&str>) -> gtk::Widget {
    let title = match os {
        Some("macos") => "macOS",
        Some("linux") => "Linux",
        Some("windows") => "Windows",
        _ => return gtk::Image::from_icon_name("computer-symbolic").upcast(),
    };
    let area = gtk::DrawingArea::builder()
        .content_width(20)
        .content_height(20)
        .valign(gtk::Align::Center)
        .tooltip_text(title)
        .build();
    area.set_draw_func(move |area, cr, _, _| {
        cr.set_source_color(&area.color());
        match title {
            "Windows" => {
                for x in [2., 11.] {
                    for y in [2., 11.] {
                        cr.rectangle(x, y, 7., 7.);
                    }
                }
                let _ = cr.fill();
            }
            "macOS" => {
                // A smiling, split face.
                cr.set_line_width(1.5);
                cr.rectangle(2., 2., 16., 16.);
                cr.move_to(6., 6.);
                cr.line_to(6., 9.);
                cr.move_to(14., 6.);
                cr.line_to(14., 9.);
                cr.move_to(11., 2.);
                cr.line_to(9., 10.);
                cr.line_to(11., 10.);
                cr.line_to(11., 18.);
                cr.move_to(5., 12.);
                cr.curve_to(8., 15., 12., 15., 15., 12.);
                let _ = cr.stroke();
            }
            _ => {
                // Penguin with a light belly and webbed feet.
                cr.set_fill_rule(gtk::cairo::FillRule::EvenOdd);
                cr.move_to(10., 1.);
                cr.curve_to(4., 1., 6., 7., 3., 11.);
                cr.curve_to(0., 15., 4., 18., 10., 18.);
                cr.curve_to(16., 18., 20., 15., 17., 11.);
                cr.curve_to(14., 7., 16., 1., 10., 1.);
                for x in [8., 12.] {
                    cr.new_sub_path();
                    cr.arc(x, 5., 1., 0., TAU);
                }
                cr.move_to(8., 7.);
                cr.line_to(12., 7.);
                cr.line_to(10., 9.);
                cr.close_path();
                cr.new_sub_path();
                cr.arc(10., 13., 3.8, 0., TAU);
                let _ = cr.fill();
                cr.rectangle(3., 17., 5., 2.);
                cr.rectangle(12., 17., 5., 2.);
                let _ = cr.fill();
            }
        }
    });
    area.upcast()
}
