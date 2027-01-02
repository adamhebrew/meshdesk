# Windows 4K 虚拟屏驱动（MttVDD）随安装包集成说明

MeshDesk Windows 安装包（`packaging/windows/meshdesk.iss`）内置了 `installvdd` 任务，用于在低分辨率物理屏或无头 Windows 被控端上按需启用 **4K@60Hz 独占虚拟屏**。

## 打包前准备（Release / 本地构建）

1. 从 [VirtualDrivers/Virtual-Display-Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) Releases 下载已签名的 `MttVDD` 驱动包（含 `MttVDD.inf`、`MttVDD.cat`、`MttVDD.dll` 与 `vdd_settings.xml`）。
2. 将驱动文件解压到仓库根目录的 `dist/drivers/mttvdd/` 目录中（确保存在 `dist/drivers/mttvdd/MttVDD.inf`）。
3. 正常执行 Inno Setup 编译 `packaging/windows/meshdesk.iss` 即可将驱动打入安装包；安装阶段勾选「安装签名 4K 虚拟屏驱动」后，安装程序会自动执行：
   ```cmd
   pnputil.exe /add-driver "<安装目录>\drivers\mttvdd\MttVDD.inf" /install
   ```
4. 若构建环境中未预置 `dist/drivers/mttvdd/`，安装包仍会正常生成，不会阻塞 CI；运行时未检测到驱动会自动安全降级至物理显示器。
