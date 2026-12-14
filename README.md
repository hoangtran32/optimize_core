# WinOpti — Resource Optimizer (Soft Nap Max + Mem Reduct RAM Cleaner)

Công cụ tối ưu tài nguyên cho Windows viết bằng **Rust** (giao diện native `eframe`/`egui` — không dùng HTML/WebView/Electron), tập trung hoàn toàn vào cơ chế **Soft Nap Max 6 tầng** an toàn tuyệt đối (không treo cửa sổ, không kill nhầm app) kết hợp **Dọn RAM kiểu Mem Reduct**.

## Mở ứng dụng giao diện (Native Desktop GUI)

Build bản release rồi chạy trực tiếp (hoặc double-click `target\release\optimize_core.exe`):

```powershell
cargo build --release
.\target\release\optimize_core.exe
```

Hoặc chỉ định file cấu hình riêng:
```powershell
.\target\release\optimize_core.exe gui --config config.toml
```

### Giao diện gọn kiểu Mem Reduct (460×560) & Chạy ngầm System Tray
- **Không cần thao tác thủ công mỗi lần mở**: Sau lần nhấn **Bắt đầu** đầu tiên (`first_run_completed = true`), mọi lần mở máy / mở app tiếp theo WinOpti tự động bật tối ưu cho **toàn bộ ứng dụng đang chạy và ứng dụng mới mở**.
- **Theo dõi RAM & CPU trực tiếp**: Thanh tiến trình RAM hệ thống, CPU tổng, dung lượng đã giải phóng và độ trễ đánh thức.
- **Thu nhỏ xuống khay hệ thống (Hidden Icons) khi bấm `X`**: App chạy ngầm nhẹ nhàng; trỏ chuột vào icon **WinOpti** để xem nhanh RAM, CPU và số tiến trình đang tối ưu, hoặc chuột phải để mở lại / dọn RAM / thoát hẳn.
- **3 tab gọn gàng**: **Ứng dụng** (chặn từng app bằng nút `Chừa` hoặc `Wake`), **Cài đặt**, và **Log**.

---

## Soft Nap Max 6 tầng + Deep Nap

1. **Tầng 1 — Tự tối ưu mọi app nền (`auto_optimize_all = true`, Soft Nap Max 6 tầng)**
   Khi ứng dụng rời khỏi focus quá `idle_seconds` (và không phát âm thanh WASAPI), WinOpti áp dụng đồng thời 6 lớp tối ưu:
   - **EcoQoS + Timer Coalescing** (`SetProcessInformation(ProcessPowerThrottling)` với `EXECUTION_SPEED | IGNORE_TIMER_RESOLUTION`): Đẩy tiến trình nền sang nhân tiết kiệm điện (E-cores) và ngăn app nền giữ xung timer 1ms gây hao CPU/giật FPS.
   - **Lowest CPU Priority** (`IDLE_PRIORITY_CLASS`): Nhường toàn bộ CPU cho game hoặc app đang làm việc.
   - **Lowest Memory Priority** (`MEMORY_PRIORITY_VERY_LOW`): Báo Windows ưu tiên nén/đẩy RAM của app nền trước khi đụng đến RAM của app đang dùng.
   - **Lowest I/O Priority** (`NtSetInformationProcess(ProcessIoPriority = IoPriorityVeryLow)`): Chặn app nền chiếm băng thông SSD/ổ cứng khi đang chơi game hoặc build code.
   - **Working Set RAM Trim** (`K32EmptyWorkingSet`): Ép nhả ngay RAM vật lý ít dùng sang Compressed Memory / Pagefile.
   - **Lowest GPU Scheduling Priority** (`D3DKMTSetProcessSchedulingPriorityClass` trong `gdi32.dll` -> `IDLE` khi ở nền, khôi phục `NORMAL` khi quay lại): Nhường hàng đợi GPU (WDDM Hardware Scheduling) cho ứng dụng hoặc trình duyệt đang thao tác.
   - **Tự động giới hạn FPS nền tầng Driver ([gpu_driver.rs](file:///e:/optimize_core/src/gpu_driver.rs))**: Tự nhận diện GPU và cấu hình trực tiếp qua DLL chính hãng (an toàn với Anti-Cheat, tự khôi phục về mặc định khi dừng):
     - **NVIDIA (`nvapi64.dll` — NVAPI DRS)**: đặt *Background Application Max Frame Rate* trên Global Profile (`20–60 FPS`).
     - **AMD (`amdadlx64.dll` — ADLX)**: hỗ trợ 2 chế độ: **Radeon™ Chill** (hạ FPS về `MinFPS` khi không thao tác) và **FRTC động (`IADLX3DFrameRateTargetControl`)** (tự khóa trần FPS toàn cục xuống `20–60 FPS` khi Alt+Tab sang trình duyệt/app làm việc và mở khóa ngay khi quay về game).
   - Ngay khoảnh khắc bạn Alt+Tab hoặc click lại app, cả 6 lớp được khôi phục nguyên trạng trong **< 1 ms** (không bao giờ gây "Not Responding" hay chết tiến trình).

2. **Tầng 2 — Danh sách tối ưu riêng (`targets`, mặc định `Deep Nap`)**
   - Những app nặng bạn muốn giữ RAM luôn gọn (thêm qua ô nhập, nút **`+ Deep Nap`**, hoặc **`+ Chọn tất cả`**) sẽ chạy **Deep Nap**: ngoài 6 tầng trên, engine tự kiểm tra mỗi `15s` và **tự re-trim RAM (`[RE-TRIM]`)** nếu app nền phình thêm `>= 15 MB`.

3. **Dọn RAM kiểu Mem Reduct, luôn chạy Admin & Khởi động cùng Windows**
   - **Luôn chạy Admin (`requireAdministrator`)**: Nhúng UAC manifest trực tiếp qua [build.rs](file:///e:/optimize_core/build.rs) nên mỗi lần mở tay đều lên thẳng quyền **Administrator** để xả được cả **Modified Page List** và **Standby List** (`NtSetSystemInformation`).
   - **Dọn RAM ngay** hoặc hẹn giờ **Tự dọn RAM mỗi N phút**: Cắt Working Set toàn bộ app an toàn + xả Standby List tầng kernel.
   - **Khởi động cùng Windows (Task Scheduler)**: Tạo task `WinOptiAutoStart` (`ONLOGON` + `HighestAvailable`, chạy cả khi dùng pin, không giới hạn 72h) để tự động mở WinOpti với quyền Admin mỗi khi đăng nhập **mà không hiện popup UAC**.

---

## Các lớp bảo vệ an toàn

- **Hardcoded Denylist ([safety.rs](file:///e:/optimize_core/src/safety.rs))**: Cấm tuyệt đối chạm vào tiến trình hệ thống, terminal đang chạy tool, Windows Defender và các Anti-Cheat (`vgc.exe`, `EasyAntiCheat.exe`, `BEService.exe`...).
- **Ancestor & Self Guard**: Không bao giờ tác động lên chính mình hoặc terminal/IDE đang chạy WinOpti.
- **WASAPI Audio Guard ([audio.rs](file:///e:/optimize_core/src/audio.rs))**: Bỏ qua app đang phát nhạc/voice.
- **State Journal + Watchdog ([state.rs](file:///e:/optimize_core/src/state.rs), [watchdog.rs](file:///e:/optimize_core/src/watchdog.rs))**: Ghi nhận `creation_time` để khôi phục sạch sẽ nếu app thoát đột ngột.

---

## Lệnh CLI (tùy chọn cho terminal)

```powershell
# Xem danh sách tiến trình, RAM và trạng thái SAFE / PROTECTED
.\target\release\optimize_core.exe list

# Chạy theo dõi tự động trên terminal
.\target\release\optimize_core.exe watch --idle 10

# Ép Soft Nap Max / khôi phục 1 app cụ thể
.\target\release\optimize_core.exe nap notepad.exe
.\target\release\optimize_core.exe resume notepad.exe

# Khôi phục toàn bộ tiến trình đang nằm trong frozen_state.json
.\target\release\optimize_core.exe recover

# Dọn RAM toàn hệ thống ngay lập tức
.\target\release\optimize_core.exe clean-ram
```
