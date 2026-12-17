use super::*;

#[test]
fn data_numbers_skip_dates_and_small_counts() {
    assert_eq!(data_numbers("11 月支出：租金 32,000 元（3 项）"), vec![32000.0]);
    assert_eq!(data_numbers("租金合计 3.2 万元"), vec![32000.0]);
    assert_eq!(data_numbers("截至 2026-11-25，工资未取得"), Vec::<f64>::new());
    assert_eq!(data_numbers("11 月 25 日记录"), Vec::<f64>::new());
    assert_eq!(data_numbers("60cm 纸箱单价 5.6 元"), vec![60.0, 5.6]);
    assert_eq!(data_numbers("2026 年"), vec![2026.0]);
}
