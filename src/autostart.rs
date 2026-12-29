//! Windows 登录自启动（任务计划，最高权限，无 UAC 提示）。

use std::os::windows::process::CommandExt;

const TASK_NAME: &str = "ClevoControlCenterAutoStart";
const TASK_FILE: &str = r"C:\Windows\System32\Tasks\ClevoControlCenterAutoStart";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn is_enabled() -> bool {
    std::path::Path::new(TASK_FILE).exists()
}

fn run_schtasks(args: &[&str]) -> Result<(), String> {
    let output = std::process::Command::new("schtasks.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("无法运行 schtasks.exe：{e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let code = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        if detail.is_empty() {
            Err(format!("schtasks 操作失败（退出码 {code}）"))
        } else {
            Err(format!("schtasks 操作失败（退出码 {code}）：{detail}"))
        }
    }
}

/// 开启/关闭当前用户的登录自启动任务。
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    if enabled {
        let exe = std::env::current_exe()
            .map_err(|e| format!("无法获取当前程序路径：{e}"))?;
        let exe_str = exe.to_string_lossy();
        if exe_str.is_empty() {
            return Err("当前程序路径为空，无法设置开机自启".into());
        }
        let tr = format!("\"{}\"", exe_str);
        run_schtasks(&[
            "/Create",
            "/TN",
            TASK_NAME,
            "/TR",
            &tr,
            "/SC",
            "ONLOGON",
            "/RL",
            "HIGHEST",
            "/F",
        ])?;
        if !is_enabled() {
            return Err("任务计划创建命令已返回成功，但未找到 ClevoControlCenterAutoStart 任务".into());
        }
        Ok(())
    } else {
        if !is_enabled() {
            return Ok(());
        }
        run_schtasks(&["/Delete", "/TN", TASK_NAME, "/F"])?;
        if is_enabled() {
            return Err("已执行删除，但任务计划文件仍然存在".into());
        }
        Ok(())
    }
}
