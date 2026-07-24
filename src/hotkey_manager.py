#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
全局热键管理器
使用Windows API注册全局热键，拦截PrintScreen键（ZZZ PrtSc）

关键特性：
1. 使用 AtomicCounter 替代 Event，避免按键信号丢失
2. 使用 Signal Event 实现即时唤醒，替代轮询
3. 看门狗机制自动检测和恢复钩子失效
4. 心跳检测确保钩子线程健康
5. 钩子回调极简化，仅设置标志不执行业务逻辑
"""

from __future__ import annotations

import ctypes
import threading
import time

from .log_manager import log_error, log_warning, log_info

# Windows API 常量
WM_QUIT = 0x0012
WM_UPDATE_TRAY = 0x8002
VK_SNAPSHOT = 0x2C
WH_KEYBOARD_LL = 13
WM_KEYDOWN = 0x0100
WM_SYSKEYDOWN = 0x0104
LLKHF_ALTDOWN = 0x20

# 超时设置
HOOK_INSTALL_TIMEOUT_S = 3.0
WATCHDOG_CHECK_INTERVAL_S = 5.0

# 看门狗空闲阈值：当用户/系统空闲超过该时间（秒）后，认为钩子可能失效
# 设计说明：
# - 游戏过程中可能有较长停顿（玩家专注对战），不宜过短
# - 但也不宜过长，否则真实钩子失效应被及时发现
# - 设置 180 秒（3 分钟）作为平衡值，覆盖大多数游戏/工作场景的正常停顿
HOOK_TIMEOUT_THRESHOLD_S = 180.0

# 看门狗最小刷新间隔：即使达到空闲阈值，两次强制重装之间也至少间隔该时间（秒）
# 防止连续触发重装导致钩子抖动，影响用户体验
WATCHDOG_MIN_REFRESH_INTERVAL_S = 300.0


# 基本类型定义
DWORD = ctypes.c_ulong
BOOL = ctypes.c_int
UINT = ctypes.c_uint
INT = ctypes.c_int
WPARAM = ctypes.c_ulonglong
LPARAM = ctypes.c_ulonglong
LRESULT = ctypes.c_longlong
HHOOK = ctypes.c_void_p
HINSTANCE = ctypes.c_void_p
HWND = ctypes.c_void_p


class KBDLLHOOKSTRUCT(ctypes.Structure):
    """键盘钩子结构体"""
    _fields_ = [
        ("vkCode", DWORD),
        ("scanCode", DWORD),
        ("flags", DWORD),
        ("time", DWORD),
        ("dwExtraInfo", ctypes.c_ulonglong),
    ]


class MSG(ctypes.Structure):
    """Windows消息结构体"""
    _fields_ = [
        ("hwnd", HWND),
        ("message", UINT),
        ("wParam", WPARAM),
        ("lParam", LPARAM),
        ("time", DWORD),
        ("pt", ctypes.c_long * 2),
    ]


# 定义回调函数类型
HOOKPROC = ctypes.WINFUNCTYPE(
    LRESULT,
    INT,
    WPARAM,
    LPARAM,
)


class AtomicCounter:
    """原子计数器 - 线程安全的整数递增/获取"""
    
    def __init__(self):
        self._value = 0
        self._lock = threading.Lock()
    
    def increment(self):
        with self._lock:
            self._value += 1
    
    def get_and_reset(self):
        with self._lock:
            val = self._value
            self._value = 0
            return val


class Heartbeat:
    """全局心跳管理器 - 检测系统活动状态"""
    
    _counter = 0
    _lock = threading.Lock()
    _last_touch_time = time.time()
    
    @classmethod
    def touch(cls):
        """触摸心跳 - 表明系统有活动"""
        with cls._lock:
            cls._counter += 1
            cls._last_touch_time = time.time()
    
    @classmethod
    def get_counter(cls):
        """获取当前心跳计数值"""
        with cls._lock:
            return cls._counter
    
    @classmethod
    def get_last_touch_time(cls):
        """获取最后一次活动时间"""
        with cls._lock:
            return cls._last_touch_time


class HotkeyManager:
    """全局热键管理器"""

    __slots__ = (
        "signal_bridge", "is_running", "hook_thread", "hHook",
        "_hook_installed_event", "_stop_event", "user32", "kernel32",
        "_hook_proc_ref", "_hook_thread_id",
        "_watchdog_thread", "_watchdog_stop_event", "_hook_refresh_msg",
        "_screenshot_counter", "_forwarder_thread", "_signal_event",
        "_last_press_tick", "_heartbeat_counter", "_hook_refresh_counter",
        "_poll_backup_thread", "_last_poll_state", "_poll_failures"
    )

    def __init__(self, signal_bridge) -> None:
        """初始化热键管理器"""
        self.signal_bridge = signal_bridge
        self.is_running = False
        self.hook_thread: threading.Thread | None = None
        self.hHook = None

        # 同步事件
        self._hook_installed_event = threading.Event()
        self._stop_event = threading.Event()

        # Windows API DLL
        self.user32 = ctypes.windll.user32
        self.kernel32 = ctypes.windll.kernel32

        # 设置API参数类型
        self._setup_api_types()

        # 回调函数引用保持
        self._hook_proc_ref = None
        self._hook_thread_id = 0

        # 截图信号（使用原子计数器替代 threading.Event，避免信号丢失）
        # threading.Event.set() 在已设置状态下是空操作，会导致按键事件丢失
        self._screenshot_counter = AtomicCounter()
        # 唤醒事件：钩子回调设置后，forwarder_loop 立即唤醒处理（替代轮询）
        self._signal_event = threading.Event()

        # 时间戳防抖
        self._last_press_tick = 0

        # 心跳检测
        self._heartbeat_counter = 0

        # 看门狗
        self._watchdog_thread: threading.Thread | None = None
        self._watchdog_stop_event = threading.Event()
        self._hook_refresh_msg = WM_UPDATE_TRAY + 1
        self._hook_refresh_counter = 0

        # 信号转发线程
        self._forwarder_thread: threading.Thread | None = None

        # 轮询备份检测（兜底机制）：当钩子丢失信号时通过 GetAsyncKeyState 轮询捕捉
        self._poll_backup_thread: threading.Thread | None = None
        self._last_poll_state = False
        self._poll_failures = 0

    def _setup_api_types(self) -> None:
        """设置Windows API函数参数类型"""
        # SetWindowsHookExW
        self.user32.SetWindowsHookExW.argtypes = [
            INT,
            HOOKPROC,
            HINSTANCE,
            DWORD,
        ]
        self.user32.SetWindowsHookExW.restype = HHOOK

        # UnhookWindowsHookEx
        self.user32.UnhookWindowsHookEx.argtypes = [HHOOK]
        self.user32.UnhookWindowsHookEx.restype = BOOL

        # CallNextHookEx
        self.user32.CallNextHookEx.argtypes = [
            HHOOK,
            INT,
            WPARAM,
            LPARAM,
        ]
        self.user32.CallNextHookEx.restype = LRESULT

        # PeekMessageW
        self.user32.PeekMessageW.argtypes = [
            ctypes.POINTER(MSG),
            HWND,
            UINT,
            UINT,
            UINT,
        ]
        self.user32.PeekMessageW.restype = BOOL

        # TranslateMessage
        self.user32.TranslateMessage.argtypes = [ctypes.POINTER(MSG)]
        self.user32.TranslateMessage.restype = BOOL

        # DispatchMessageW
        self.user32.DispatchMessageW.argtypes = [ctypes.POINTER(MSG)]
        self.user32.DispatchMessageW.restype = LRESULT

        # WaitMessage
        self.user32.WaitMessage.argtypes = []
        self.user32.WaitMessage.restype = BOOL

        # GetLastError
        self.kernel32.GetLastError.argtypes = []
        self.kernel32.GetLastError.restype = DWORD

        # PostThreadMessageW
        self.user32.PostThreadMessageW.argtypes = [
            DWORD,
            UINT,
            WPARAM,
            LPARAM,
        ]
        self.user32.PostThreadMessageW.restype = BOOL

        # GetAsyncKeyState - 用于轮询备份检测
        self.user32.GetAsyncKeyState.argtypes = [INT]
        self.user32.GetAsyncKeyState.restype = ctypes.c_short

    def start(self) -> bool:
        """启动热键监听"""
        if self.is_running:
            return True

        try:
            self._hook_installed_event.clear()
            self._stop_event.clear()
            self._watchdog_stop_event.clear()
            self._signal_event.clear()

            # 启动钩子线程
            self.hook_thread = threading.Thread(
                target=self._hook_thread_main,
                daemon=True,
                name="HotkeyHook"
            )
            self.hook_thread.start()

            # 等待钩子安装完成
            if self._hook_installed_event.wait(timeout=HOOK_INSTALL_TIMEOUT_S):
                self.is_running = True

                # 启动信号转发线程
                self._forwarder_thread = threading.Thread(
                    target=self._forwarder_loop,
                    daemon=True,
                    name="HotkeyForwarder"
                )
                self._forwarder_thread.start()

                # 启动看门狗线程
                self._watchdog_thread = threading.Thread(
                    target=self._watchdog_loop,
                    daemon=True,
                    name="HotkeyWatchdog"
                )
                self._watchdog_thread.start()

                # 启动轮询备份线程 - 兜底机制：当钩子由于系统卡顿/防病毒软件干扰等丢失信号时，确保截图键仍可被响应
                self._poll_backup_thread = threading.Thread(
                    target=self._poll_backup_loop,
                    daemon=True,
                    name="HotkeyPollBackup"
                )
                self._poll_backup_thread.start()

                log_info(
                    "hotkey",
                    f"热键管理器启动成功, 钩子线程ID: {self._hook_thread_id}, 已启动轮询备份机制"
                )
                log_info(
                    "hotkey",
                    f"看门狗阈值配置: 空闲{HOOK_TIMEOUT_THRESHOLD_S:.0f}秒触发, "
                    f"最小重装间隔{WATCHDOG_MIN_REFRESH_INTERVAL_S:.0f}秒, "
                    f"检查周期{WATCHDOG_CHECK_INTERVAL_S:.0f}秒"
                )
                return True
            else:
                return False

        except Exception as e:
            log_error("hotkey", f"启动热键管理器失败", e)
            return False

    def stop(self) -> None:
        """停止热键监听"""
        if not self.is_running:
            return

        self.is_running = False
        self._stop_event.set()
        self._watchdog_stop_event.set()
        self._signal_event.set()

        if self.hHook:
            try:
                self.user32.UnhookWindowsHookEx(self.hHook)
                self.hHook = None
                log_info("hotkey", "钩子已反注册")
            except Exception as e:
                log_error("hotkey", "UnhookWindowsHookEx 失败", e)

        if self._hook_thread_id:
            self.user32.PostThreadMessageW(self._hook_thread_id, WM_QUIT, 0, 0)

        log_info("hotkey", "热键管理器停止")

        # 清理轮询备份线程引用（线程为 daemon，会自动随进程退出）
        self._poll_backup_thread = None

        # 不使用 join，避免阻塞主线程
        # 线程是 daemon，会自动随进程退出

    def _hook_thread_main(self) -> None:
        """钩子线程主循环"""

        @HOOKPROC
        def keyboard_proc(nCode, wParam, lParam):
            """键盘钩子回调函数 - 极简化，仅设置标志"""
            # 关键：即使是异常情况也要始终调用 CallNextHookEx，避免阻塞系统钩子链
            try:
                if nCode < 0:
                    return self.user32.CallNextHookEx(None, nCode, wParam, lParam)

                self._heartbeat_counter += 1
                Heartbeat.touch()

                kb_struct = ctypes.cast(lParam, ctypes.POINTER(KBDLLHOOKSTRUCT)).contents

                # 仅处理 PrintScreen 按键（无 Alt 修饰）
                if kb_struct.vkCode == VK_SNAPSHOT:
                    if wParam == WM_KEYDOWN or wParam == WM_SYSKEYDOWN:
                        is_alt_down = (kb_struct.flags & LLKHF_ALTDOWN) != 0

                        if not is_alt_down:
                            now = self.kernel32.GetTickCount()
                            if now - self._last_press_tick >= 100:
                                self._last_press_tick = now
                                self._screenshot_counter.increment()
                                self._signal_event.set()
                                log_info("hotkey", "钩子捕获截图键")
                            return 1  # 阻断 PrintScreen 的默认行为（避免被游戏/全屏应用截获）
            except Exception as e:
                # 即便出现异常也不吞噬钩子链
                log_error("hotkey", "键盘钩子回调异常", e)

            return self.user32.CallNextHookEx(None, nCode, wParam, lParam)

        self._hook_proc_ref = keyboard_proc

        # 安装钩子
        self.hHook = self.user32.SetWindowsHookExW(
            WH_KEYBOARD_LL,
            self._hook_proc_ref,
            None,
            0
        )

        if not self.hHook:
            error_code = self.kernel32.GetLastError()
            log_error("hotkey", f"安装键盘钩子失败，错误码: {error_code}")
            return

        log_info("hotkey", "键盘钩子安装成功")
        self._hook_installed_event.set()

        self._hook_thread_id = self.kernel32.GetCurrentThreadId()

        msg = MSG()
        PM_REMOVE = 0x0001

        while not self._stop_event.is_set():
            ret = self.user32.GetMessageW(
                ctypes.byref(msg),
                None,
                0,
                0,
            )
            if ret == 0 or ret == -1:
                break
            if self._stop_event.is_set():
                break

            if msg.message == self._hook_refresh_msg:
                self._reinstall_hook()
                continue

            self.user32.TranslateMessage(ctypes.byref(msg))
            self.user32.DispatchMessageW(ctypes.byref(msg))

        if self.hHook:
            try:
                self.user32.UnhookWindowsHookEx(self.hHook)
                self.hHook = None
                log_info("hotkey", "钩子线程退出时反注册钩子成功")
            except Exception as e:
                log_error("hotkey", "钩子线程退出时反注册钩子失败", e)

        log_info("hotkey", "钩子线程结束")

    def _reinstall_hook(self):
        """重新安装钩子"""
        if not self.is_running:
            return

        try:
            if self.hHook:
                self.user32.UnhookWindowsHookEx(self.hHook)
                self.hHook = None

            time.sleep(0.1)

            self.hHook = self.user32.SetWindowsHookExW(
                WH_KEYBOARD_LL,
                self._hook_proc_ref,
                None,
                0
            )

            if self.hHook:
                self._hook_refresh_counter += 1
                log_info("hotkey", f"钩子重装成功，次数: {self._hook_refresh_counter}")
            else:
                log_error("hotkey", f"钩子重装失败，错误码: {self.kernel32.GetLastError()}")
        except Exception as e:
            log_error("hotkey", f"钩子重装异常", e)

    def _forwarder_loop(self) -> None:
        """信号转发线程：事件唤醒模式，处理所有积压信号"""
        log_info("hotkey", "转发线程启动")
        while not self._stop_event.is_set():
            try:
                triggered = self._signal_event.wait(timeout=0.1)
                if self._stop_event.is_set():
                    break

                count = self._screenshot_counter.get_and_reset()
                if triggered:
                    self._signal_event.clear()

                if count > 0:
                    log_info("hotkey", f"收到截图信号, 积压{count}次, 转发到主线程")
                    for _ in range(count):
                        try:
                            self.signal_bridge.emit_screenshot()
                        except Exception as e:
                            log_error("hotkey", f"转发截图信号失败", e)
            except Exception as e:
                log_error("hotkey", f"转发线程异常", e)
                self._signal_event.clear()
        log_info("hotkey", "转发线程结束")

    def _watchdog_loop(self) -> None:
        """
        看门狗循环：检测钩子线程是否正常工作

        双层判断逻辑：
        1. 空闲时间阈值：连续无心跳超过 HOOK_TIMEOUT_THRESHOLD_S（默认180秒）
           才认为是可能的钩子失效；之前的60秒太短，游戏/工作时的正常停顿会
           被误判触发重装
        2. 最小刷新间隔：即使达到空闲阈值，两次重装之间至少间隔
           WATCHDOG_MIN_REFRESH_INTERVAL_S（默认300秒），避免钩子抖动

        注意：只有当用户/系统真正处于完全静止状态时，才认为钩子异常；
        游戏中常见的长时间无按键（如专注对战、看剧情）现在不会被误判。
        """
        REFRESH_INTERVAL = WATCHDOG_CHECK_INTERVAL_S
        last_heartbeat = self._heartbeat_counter
        last_refresh_time = time.time()
        cycle_count = 0

        while not self._watchdog_stop_event.is_set():
            try:
                current_heartbeat = self._heartbeat_counter
                current_time = time.time()
                cycle_count += 1

                # 每 30 个周期（约 150 秒）记录一次看门狗状态，便于排查
                if cycle_count % 30 == 0:
                    idle_time = current_time - Heartbeat.get_last_touch_time()
                    time_since_last_refresh = current_time - last_refresh_time
                    log_info("hotkey",
                        f"看门狗心跳: idle={idle_time:.1f}s "
                        f"(阈值{HOOK_TIMEOUT_THRESHOLD_S}s), "
                        f"距离上次重装={time_since_last_refresh:.1f}s "
                        f"(最小间隔{WATCHDOG_MIN_REFRESH_INTERVAL_S}s)"
                    )

                if current_heartbeat == last_heartbeat:
                    idle_time = current_time - Heartbeat.get_last_touch_time()
                    if idle_time < HOOK_TIMEOUT_THRESHOLD_S:
                        # 空闲时间未达阈值，属于正常空闲，继续等待
                        last_heartbeat = current_heartbeat
                        self._watchdog_stop_event.wait(REFRESH_INTERVAL)
                        continue

                    time_since_last_refresh = current_time - last_refresh_time
                    if time_since_last_refresh < WATCHDOG_MIN_REFRESH_INTERVAL_S:
                        # 距离上次重装太近，暂不重装避免抖动
                        last_heartbeat = current_heartbeat
                        self._watchdog_stop_event.wait(REFRESH_INTERVAL)
                        continue

                    log_warning(
                        "hotkey",
                        f"看门狗触发钩子重装: 空闲{idle_time:.0f}秒"
                        f"(阈值{HOOK_TIMEOUT_THRESHOLD_S:.0f}秒), "
                        f"距上次重装{time_since_last_refresh:.0f}秒"
                    )
                    self.user32.PostThreadMessageW(self._hook_thread_id, self._hook_refresh_msg, 0, 0)
                    last_refresh_time = current_time

                last_heartbeat = current_heartbeat
                self._watchdog_stop_event.wait(REFRESH_INTERVAL)

            except Exception as e:
                log_error("hotkey", f"看门狗线程异常", e)
                time.sleep(1.0)

    def _poll_backup_loop(self) -> None:
        """
        轮询备份检测循环 - 兜底机制

        工作原理：
        - 每 50ms 调用一次 GetAsyncKeyState(VK_SNAPSHOT) 检测截图键状态
        - 当从"未按下"变为"按下"时（即上升沿），触发截图信号
        - 作为钩子捕获的备用方案，覆盖以下场景：
          1. 钩子线程被防病毒软件/UAC限制临时阻塞
          2. 应用退到托盘后钩子消息队列积压
          3. 系统繁忙导致钩子回调延迟或丢失
        - 通过与钩子的去重机制（共享 _last_press_tick），避免重复触发
        """
        POLL_INTERVAL_S = 0.05  # 50ms 轮询一次，即 20Hz（足够即时且开销极低）

        # 启动时同步当前状态，避免启动前已按下的按键被误判
        try:
            initial_state = bool(self.user32.GetAsyncKeyState(VK_SNAPSHOT) & 0x8000)
            self._last_poll_state = initial_state
        except Exception:
            pass

        while not self._stop_event.is_set():
            try:
                if self._stop_event.wait(timeout=POLL_INTERVAL_S):
                    break

                # GetAsyncKeyState 的高位（0x8000）表示按键当前是否被按下
                state = bool(self.user32.GetAsyncKeyState(VK_SNAPSHOT) & 0x8000)

                # 检测上升沿：从未按下变为按下
                if state and not self._last_poll_state:
                    # 与钩子共享防抖，避免与钩子信号重复
                    now = self.kernel32.GetTickCount()
                    with_time = False
                    if now - self._last_press_tick >= 100:
                        self._last_press_tick = now
                        with_time = True

                    if with_time:
                        self._poll_failures = 0
                        log_info("hotkey", "轮询备份捕获截图键（钩子可能丢失信号）")
                        self._screenshot_counter.increment()
                        self._signal_event.set()
                    else:
                        # 距离上次触发不足 100ms，认为是抖动或重复触发，静默忽略
                        pass

                self._last_poll_state = state

            except Exception as e:
                self._poll_failures += 1
                if self._poll_failures == 1 or self._poll_failures % 100 == 0:
                    log_warning("hotkey", f"轮询备份异常({self._poll_failures}次): {e}")
                # 异常时继续轮询
                if not self._stop_event.wait(timeout=0.1):
                    continue

        log_info("hotkey", "轮询备份线程结束")