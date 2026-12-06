using System.Reflection;
using System.Windows.Controls;

namespace BlankOnLabs.Views;

public partial class AboutPage : Page
{
    public AboutPage()
    {
        InitializeComponent();
        var v = Assembly.GetExecutingAssembly().GetName().Version;
        Version.Text = v is null ? "" : $"Version {v.Major}.{v.Minor}.{v.Build}";
    }
}
