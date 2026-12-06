using System.Windows.Controls;
using Blankonlabs.V1;
using BlankOnLabs.Core;
using BlankOnLabs.ViewModels;
using CommunityToolkit.Mvvm.ComponentModel;

namespace BlankOnLabs.Dialogs;

public partial class NewVmView : UserControl
{
    public NewVmView() => InitializeComponent();
}

/// <summary>The New Virtual Machine form (crates/gui/src/vms.rs, <c>new_vm</c>). Paths are paths on the master.</summary>
public sealed class NewVmViewModel : ObservableObject
{
    public NewVmViewModel(IEnumerable<string> taken) => _name = Fmt.SuggestVmName(taken);

    public IReadOnlyList<string> Sources { get; } = ["An installer ISO", "An existing disk image", "An empty disk"];

    private string _name;
    public string Name { get => _name; set { if (SetProperty(ref _name, value)) Changed?.Invoke(); } }

    private double _memoryGb = 4;
    public double MemoryGb { get => _memoryGb; set => SetProperty(ref _memoryGb, value); }

    private double _cpus = 2;
    public double Cpus { get => _cpus; set => SetProperty(ref _cpus, value); }

    private double _diskGb = 40;
    public double DiskGb { get => _diskGb; set => SetProperty(ref _diskGb, value); }

    private int _sourceIndex;
    public int SourceIndex
    {
        get => _sourceIndex;
        set
        {
            if (SetProperty(ref _sourceIndex, value))
            {
                Path = "";
                OnPropertyChanged(nameof(NeedsPath));
                OnPropertyChanged(nameof(PathTitle));
                OnPropertyChanged(nameof(PathHint));
                Changed?.Invoke();
            }
        }
    }

    public bool NeedsPath => SourceIndex != 2;
    public string PathTitle => SourceIndex == 0 ? "Installer ISO" : "Disk image";
    public string PathHint => SourceIndex == 0 ? Texts.PathOnMasterHint : "Path on the master, e.g. /home/…/disk.qcow2";

    private string _path = "";
    public string Path { get => _path; set { if (SetProperty(ref _path, value)) Changed?.Invoke(); } }

    /// <summary>Raised when validity may have changed.</summary>
    public event Action? Changed;

    public bool IsValid => Name.Trim().Length > 0 && (!NeedsPath || Path.Trim().Length > 0);

    public CreateVmRequest Request()
    {
        var path = Path.Trim();
        return new CreateVmRequest
        {
            Name = Name.Trim(),
            MemoryMb = (uint)Math.Clamp(Math.Round(MemoryGb), 1, 64) * 1024,
            Cpus = (uint)Math.Clamp(Math.Round(Cpus), 1, 32),
            DiskGb = (uint)Math.Clamp(Math.Round(DiskGb), 8, 2000),
            Iso = SourceIndex == 0 ? path : "",
            ImportPath = SourceIndex == 1 ? path : "",
        };
    }
}

public static class NewVmDialog
{
    /// <summary>The new VM, or null if cancelled.</summary>
    public static async Task<VmInfo?> ShowAsync(MainViewModel main)
    {
        var vm = new NewVmViewModel(main.Data.Vms.Select(v => v.Name));
        var view = new NewVmView { DataContext = vm };
        var d = main.Ui.Dialogs.Create("New Virtual Machine", view, "Create");
        d.IsPrimaryButtonEnabled = vm.IsValid;
        vm.Changed += () => d.IsPrimaryButtonEnabled = vm.IsValid;
        VmInfo? created = null;
        var ok = await main.Ui.Dialogs.FormAsync(d, view, async () =>
        {
            var c = main.Client ?? throw new MasterException("Not connected to the master.");
            var req = vm.Request();
            if (req.ImportPath.Length > 0)
            {
                main.Ui.Toast(Texts.ImportingDisk);
            }
            created = await c.CreateVmAsync(req);
        });
        return ok ? created : null;
    }
}
