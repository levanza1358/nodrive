using System.ComponentModel;
using System.Windows;
using System.Windows.Controls;

namespace NoDrive.Desktop;

public partial class MainWindow : Window
{
    internal MainViewModel ViewModel { get; }

    public MainWindow()
    {
        InitializeComponent();
        ViewModel = new MainViewModel(Dispatcher);
        DataContext = ViewModel;
        Loaded += async (_, _) =>
        {
            await ViewModel.Initialization;
            PasswordInput.Password = ViewModel.Password;
        };
        StateChanged += (_, _) =>
        {
            if (WindowState == WindowState.Minimized) Hide();
        };
    }

    private void PasswordBox_PasswordChanged(object sender, RoutedEventArgs e) =>
        ViewModel.Password = ((PasswordBox)sender).Password;

    private void Window_Closing(object? sender, CancelEventArgs e)
    {
        if (System.Windows.Application.Current is App app && !app.IsExplicitExit)
        {
            e.Cancel = true;
            Hide();
        }
    }
}
