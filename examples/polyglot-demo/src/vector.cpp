#include <iostream>
#include <vector>
#include <algorithm>

template <typename T>
T sum(const std::vector<T>& v) {
    T total{};
    for (const auto& x : v) total += x;
    return total;
}

int main() {
    std::vector<int> nums{5, 3, 8, 1};
    std::sort(nums.begin(), nums.end());
    std::cout << "sum=" << sum(nums) << '\n';
    return 0;
}
