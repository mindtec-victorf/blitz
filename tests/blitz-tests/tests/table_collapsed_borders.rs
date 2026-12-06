use blitz_test_harness::Harness;

/// Returns the border-box height of a `border-collapse: collapse` table of five 16px rows, with `row_style` on each
/// `<tr>` and `cell_style` on each `<td>`.
fn table_height(row_style: &str, cell_style: &str) -> f32 {
    let row = format!(
        "<tr style='{row_style}'><td style='padding: 0; {cell_style}'>x</td><td style='padding: 0; {cell_style}'>y</td></tr>"
    );
    let html = format!(
        "<html><body style='margin: 0; font: 12px/16px sans-serif'>\
         <table id=t style='border-collapse: collapse'>{}</table></body></html>",
        row.repeat(5)
    );
    Harness::from_html(&html).layout_rect("#t").height
}

/// A collapsed border on the rows takes the same room as in browsers: one border track above each row.
#[test]
fn row_borders_take_room_between_rows() {
    assert_eq!(table_height("border-top: 1px solid black", ""), 85.0);
}

/// A collapsed cell border is counted once, not once in the cell and once between the cells.
#[test]
fn cell_borders_are_counted_once() {
    assert_eq!(table_height("", "border-top: 1px solid black"), 85.0);
    assert_eq!(table_height("", "border-top: 2px solid black"), 90.0);
}

/// The widest border on a grid line sets that line's track, and a hidden border suppresses it.
#[test]
fn widest_border_wins_and_hidden_suppresses() {
    assert_eq!(
        table_height("border-top: 3px solid black", "border-top: 1px solid black"),
        95.0
    );
    assert_eq!(
        table_height("border-top: hidden", "border-top: 4px solid black"),
        80.0
    );
}
