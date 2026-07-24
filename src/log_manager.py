#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
日志管理器模块
统一管理应用程序日志，支持按级别过滤和自动滚动

关键特性：
1. 记录 INFO 及以上级别，保留软件运行时重要信息
2. 自动按大小滚动日志文件
3. 提供全局日志获取接口，子 logger 共享父 logger 的 handler
4. 强制使用 UTF-8 编码（解决 Windows 中文系统控制台/文件乱码问题）
5. 线程安全的 logger 初始化
"""

import logging
import os
import sys
import threading
from pathlib import Path
from logging.handlers import RotatingFileHandler

LOG_FILE_NAME = "zzz_prtsc.log"
LOG_MAX_SIZE_BYTES = 10 * 1024 * 1024
LOG_BACKUP_COUNT = 3
LOG_LEVEL = logging.INFO

# 主 logger 名称
ROOT_LOGGER_NAME = "ZZZ_PrtSc"

_logger_lock = threading.Lock()
_logger_initialized = False


def get_log_dir() -> Path:
    """获取日志目录路径"""
    app_data_dir = Path(os.environ.get("APPDATA", str(Path.home()))) / "ZZZ_PrtSc"
    log_dir = app_data_dir / "logs"
    log_dir.mkdir(parents=True, exist_ok=True)
    return log_dir


def get_log_file_path() -> Path:
    """获取日志文件路径"""
    return get_log_dir() / LOG_FILE_NAME


def _ensure_root_logger() -> logging.Logger:
    """确保根 logger 已正确配置（线程安全）"""
    global _logger_initialized

    with _logger_lock:
        root_logger = logging.getLogger(ROOT_LOGGER_NAME)
        root_logger.setLevel(LOG_LEVEL)
        root_logger.propagate = False

        # 仅在尚未添加 handler 时进行初始化
        if not root_logger.handlers:
            log_dir = get_log_dir()
            log_file = log_dir / LOG_FILE_NAME

            file_handler = RotatingFileHandler(
                str(log_file),
                maxBytes=LOG_MAX_SIZE_BYTES,
                backupCount=LOG_BACKUP_COUNT,
                encoding="utf-8"
            )

            # 时间戳格式使用 ISO 格式便于跨时区/跨语言阅读
            formatter = logging.Formatter(
                fmt="%(asctime)s.%(msecs)03d | %(levelname)-7s | %(name)-20s | %(message)s",
                datefmt="%Y-%m-%d %H:%M:%S"
            )
            file_handler.setFormatter(formatter)
            root_logger.addHandler(file_handler)

            _logger_initialized = True

        return root_logger


def _format_message(module: str, message: str) -> str:
    """格式化日志消息，包含模块标签"""
    return f"[{module}] {message}"


def get_logger(name: str = ROOT_LOGGER_NAME) -> logging.Logger:
    """获取日志记录器，自动应用 UTF-8 编码解决中文乱码"""
    root_logger = _ensure_root_logger()

    if name == ROOT_LOGGER_NAME or not name:
        return root_logger

    # 子 logger 必须以 ROOT_LOGGER_NAME 为前缀以继承 handler
    full_name = f"{ROOT_LOGGER_NAME}.{name}" if not name.startswith(ROOT_LOGGER_NAME) else name
    child_logger = logging.getLogger(full_name)
    child_logger.setLevel(LOG_LEVEL)
    child_logger.propagate = True

    return child_logger


def log_error(module: str, message: str, exc: Exception = None) -> None:
    """记录错误日志"""
    logger = get_logger(module)
    if exc:
        logger.error(_format_message(module, f"{message}: {exc}"))
    else:
        logger.error(_format_message(module, message))


def log_warning(module: str, message: str) -> None:
    """记录警告日志"""
    get_logger(module).warning(_format_message(module, message))


def log_info(module: str, message: str) -> None:
    """记录信息日志"""
    get_logger(module).info(_format_message(module, message))


def flush_logs() -> None:
    """强制刷新所有日志 handler，确保关键日志及时写入磁盘"""
    root_logger = logging.getLogger(ROOT_LOGGER_NAME)
    for handler in root_logger.handlers:
        try:
            handler.flush()
        except Exception:
            pass


def get_logger_summary() -> dict:
    """获取日志系统状态摘要（用于调试）"""
    root_logger = logging.getLogger(ROOT_LOGGER_NAME)
    log_file = get_log_file_path()
    file_size = log_file.stat().st_size if log_file.exists() else 0

    return {
        "log_file_path": str(log_file),
        "log_file_exists": log_file.exists(),
        "log_file_size_bytes": file_size,
        "root_logger_handlers": len(root_logger.handlers),
        "root_logger_level": logging.getLevelName(root_logger.level),
        "root_logger_name": ROOT_LOGGER_NAME,
    }
