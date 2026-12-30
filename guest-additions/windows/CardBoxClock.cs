// Sets the clock of Windows after the machine was suspended, or the computer
// asleep: Windows reads the hardware clock only when it starts.
// Setup.exe compiles it with the compiler that comes with Windows.
//
// Regola l'orologio di Windows dopo una sospensione della macchina, o dopo
// lo stop del computer: Windows legge l'orologio hardware solo all'avvio.
// Setup.exe lo compila con il compilatore che c'e' in Windows.

using System;
using System.IO;
using System.Runtime.InteropServices;
using System.ServiceProcess;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;

class CardBoxClock : ServiceBase
{
    const string Port = @"\\.\Global\org.cardbox.time";

    [StructLayout(LayoutKind.Sequential)]
    struct SystemTime
    {
        public ushort Year, Month, DayOfWeek, Day, Hour, Minute, Second, Milliseconds;
    }

    [DllImport("kernel32", SetLastError = true)]
    static extern bool SetSystemTime(ref SystemTime time);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool SetLocalTime(ref SystemTime time);
    [DllImport("kernel32", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern SafeFileHandle CreateFile(string name, uint access, uint share,
        IntPtr security, uint disposition, uint flags, IntPtr template);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool ReadFile(SafeFileHandle file, byte[] data, int size, out int read,
        IntPtr overlapped);

    static void Main()
    {
        CardBoxClock service = new CardBoxClock();
        service.ServiceName = "CardBoxClock";
        Run(service);
    }

    protected override void OnStart(string[] args)
    {
        Thread thread = new Thread(Listen);
        thread.IsBackground = true;
        thread.Start();
    }

    static void Listen()
    {
        byte[] data = new byte[256];
        while (true)
        {
            // Read and write, nobody else, only if it exists.
            using (SafeFileHandle port = CreateFile(Port, 0xC0000000, 0, IntPtr.Zero, 3, 0, IntPtr.Zero))
            {
                int read;
                while (!port.IsInvalid && ReadFile(port, data, data.Length, out read, IntPtr.Zero))
                {
                    if (read > 0)
                        Set(Encoding.ASCII.GetString(data, 0, read));
                    else
                        Thread.Sleep(1000);
                }
            }
            Thread.Sleep(5000);
        }
    }

    // "MILLISECONDS utc" or "MILLISECONDS local", since 1970.
    static void Set(string text)
    {
        string[] lines = text.Split(new char[] { '\n' }, StringSplitOptions.RemoveEmptyEntries);
        if (lines.Length == 0)
            return;
        string[] parts = lines[lines.Length - 1].Trim().Split(' ');
        long ms;
        if (parts.Length != 2 || !long.TryParse(parts[0], out ms) || ms < 0 || ms > 253402300799999)
            return;
        bool local = parts[1] == "local";
        DateTime t = new DateTime(1970, 1, 1).AddMilliseconds(ms);
        DateTime now = local ? DateTime.Now : DateTime.UtcNow;
        if (Math.Abs((t - now).TotalSeconds) < 1)
            return;
        SystemTime s = new SystemTime();
        s.Year = (ushort)t.Year;
        s.Month = (ushort)t.Month;
        s.Day = (ushort)t.Day;
        s.Hour = (ushort)t.Hour;
        s.Minute = (ushort)t.Minute;
        s.Second = (ushort)t.Second;
        s.Milliseconds = (ushort)t.Millisecond;
        if (local)
        {
            // Twice: the first time Windows may use the daylight saving of
            // the old date.
            SetLocalTime(ref s);
            SetLocalTime(ref s);
        }
        else
        {
            SetSystemTime(ref s);
        }
    }
}
